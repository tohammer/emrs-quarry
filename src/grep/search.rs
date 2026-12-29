//! One search of the grep service: walk a directory, search each file for the primary filter, collect the kept
//! lines with their match positions and the context lines around them, and hand the results to an [`Output`]
//! (specs `2026-10-10-grep.md`, "The service", and `2026-10-11-grep-context-lines.md`). The engine is ripgrep's
//! library crates (ADR 0011); this file has no emrs types in it.
//!
//! **Threads.** [`Search::run`] blocks its caller while the `ignore` crate's parallel walker runs one thread per
//! core. Each walker thread has its own `grep_searcher::Searcher` and its own clone of the [`Filters`], opens the
//! file entries it is given and searches them. There is no other thread and no queue between the walker threads
//! and the output.
//!
//! **What is searched.** The walker of `src/walk.rs` with an entry filter built from the path filters: a
//! directory is entered unless [`Filters::skip_dir`] (literal exclude path filters only), a file is kept when
//! [`Filters::keep_file`]. Only regular
//! files are opened. Symbolic links are left out altogether, also those to files, as `rg` does (the index lists
//! links to files): a file reached through a link would be found twice, and an edit of the results would
//! reach it by two paths. A link is not counted as searched or skipped. A file in which the searcher meets a NUL byte is binary and
//! gives no lines, also not those found before that byte. (The searcher does not look further than it reads: a
//! file that fills the line cap before its NUL byte is read counts as text.) A byte order mark selects the
//! encoding, otherwise the bytes are taken as UTF-8. A file that fails while it is read gives no lines either
//! and is counted as skipped.
//!
//! **Long lines.** A line that does not fit into the line buffer ([`MAX_BUFFER`]) is left out: it is neither a kept
//! line nor a context line, and the others are found with their numbers. The first search of such a file fails, and
//! only then the file is read again, twice: to find the long lines, and to search it with an empty line in the place
//! of each (`long_lines.rs`), which the sink drops. So other files cost nothing more, and no more than
//! one buffer is in use. A NUL byte in a long line still makes the file binary. The file is counted in `long_lines`,
//! and its item is marked: a replacement leaves such a file alone, so its kept lines get an empty list of new texts.
//! Both reads ask whether the search was stopped, since such a file can be of any size. The second ends where the first
//! did, so a file that grows on its last line is searched as it was then.
//!
//! **Lines.** For every line the primary filter matches, the terminator (`\n` and a `\r` before it) is removed
//! and [`Filters::keep_line`] decides on the whole line. The text that is sent is the line as UTF-8, converted
//! lossily when it is not valid, and cut after `max_columns` characters; either sets `inexact`, and so does
//! U+FFFD in a line of a UTF-16 file, which the conversion puts in for malformed UTF-16. The matches are
//! found on the whole line ([`Filters::line_spans`]) and reported as positions in the text that is sent: a
//! match that crosses the cut ends at the cut, one beyond it is not reported. A line that passes both is a
//! *kept line*. With a replacement template, a kept line that is not `inexact` also gets the new text of each
//! primary match ([`Filters::replacements`]).
//!
//! **Context.** With `before` or `after` above 0, a line that is not kept and lies at most `before` lines before
//! or at most `after` lines after a kept line of its file is a *context line* (ADR 0014). It is sent in place
//! among the kept lines, with its text made like theirs, without match positions and with `context` set; the
//! line filters are not asked. The searcher is given the same two distances. It counts them from the matches
//! of the primary filter, so what it reports besides the kept lines (its context lines, and the matches that
//! [`Filters::keep_line`] drops) holds every line that can qualify and more. The sink decides by line number:
//! such a line is taken when the last kept line is at most `after` lines back; otherwise it is held back, the
//! last `before` of them, and taken when a kept line follows closely enough. So a dropped match can be the
//! context of a kept line and has no context of its own, and every line is sent once. With both distances 0 the
//! searcher reports matches only and nothing is held.
//!
//! **Cap.** The cap counts kept lines; context lines are not counted anywhere. A counter shared by all threads
//! holds the kept lines of the finished files. A thread collects the lines of its file privately and stops
//! reading the file when its kept lines and the counter together reach `max_lines`: the kept line at which it
//! stops has its lines before and not its lines after. When the file is done, it adds to the counter what
//! still fits and keeps only that many of its kept lines, the first ones, cutting its lines after the last of
//! them. So the counter never exceeds `max_lines`, and every counted line is delivered. The thread whose lines
//! bring the counter to `max_lines` sets `truncated` and the stop flag; every thread returns `WalkState::Quit`
//! at its next entry and stops reading its current file at the next line the searcher reports. `truncated`
//! therefore also is true when the tree holds exactly `max_lines` kept lines.
//!
//! **Counting beyond the cap** (ADR 0025). With `count_up_to` above `max_lines`, filling the cap does not set
//! the stop flag: the walk goes on, sends nothing more, and counts the kept lines it finds in a second shared
//! counter, *beyond*, which holds the kept lines that were not delivered. A file whose kept lines and the
//! counter reach `max_lines`, or that is opened after the cap was filled, is read on in counting mode instead of
//! being left: its further kept lines are only counted, privately, without their text, positions, replacements
//! or context lines. When the file is done, `reserve` grants it what still fits as before, and the kept lines it
//! collected but was not granted and those it counted go to *beyond* together. So every kept line of a file
//! that was read to its end is either delivered or in *beyond*, whatever the threads' timing, and `total` is
//! `max_lines` plus *beyond*, at most `count_up_to`. The thread whose addition brings the total to
//! `count_up_to` sets the stop flag; a file in counting mode also stops when its own count and *beyond* reach
//! it, so a single large file is not read further than the bound. Only the bound stops the counting early, so a
//! `total` below `count_up_to` holds the whole tree. A file found binary adds nothing to *beyond*, also when it
//! filled the cap before its NUL byte (its delivered lines stay, as without counting); one that the bound stops
//! in counts as text. With `count_up_to` at or below `max_lines`, nothing is counted beyond the cap and the
//! search stops there as without it; `total` is then `count_up_to`. The file items collected for sorting are
//! sent when the budget runs out during the count, as during the walk.
//!
//! **Order.** Finished file items go into a buffer behind a mutex until `sort_budget` has passed since the
//! search started. The first thread that notices the deadline (at a walk entry or when it has an item) sorts
//! the buffer by path and sends it; from then on every thread sends its items itself, in the order they are
//! found. If the walk ends while the buffer still exists, it is sent sorted and the summary says `sorted`.
//! A thread inside a large file does not notice the deadline until that file is done.
//!
//! **Backpressure.** All sends happen while holding the buffer's mutex, and [`Output::send`] may block. While
//! the consumer is slow, one thread waits in `send` and each other thread that has finished a file with matches
//! waits for the mutex, holding that one item; threads without matches go on. Nothing else is queued.
//!
//! **Cancellation.** [`Output::is_cancelled`] is asked at every walk entry, and a `send` that reports the
//! output closed has the same effect: the stop flag is set, the walk quits, and no summary is sent.

use crate::grep::filter::{Filters, Span};
use crate::grep::long_lines::{self, LongLine};
use crate::walk::{self, EntryFilter, IgnoreFiles, WalkOptions};
use grep_matcher::LineTerminator;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkFinish, SinkMatch};
use ignore::{WalkParallel, WalkState};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The largest line buffer of a walker thread: 64 MiB. The searcher reads a file through a buffer that must hold
/// a whole line (and the lines before it that may become context), so without a bound a file of some GB without
/// a line end is read into memory. A line that does not fit is left out (module docs, "Long lines"); when the lines
/// fit but not with their context, the file is searched without context. `quarry-grep--max-line` in
/// `lisp/quarry-grep.el` is the same limit. Measured (`docs/architecture/grep.md`, "Memory"): 8 threads that
/// meet such files at once take 0.5 GB.
pub const MAX_BUFFER: usize = 64 << 20;

/// What one search is asked to do; the checked form of the `(:search …)` request.
pub struct Config {
    /// Absolute path of an existing directory.
    pub dir: PathBuf,
    pub filters: Filters,
    /// Restricts the files to these types; `None` means all files.
    pub types: Option<ignore::types::Types>,
    /// Path globs relative to `dir`, asked after the walker's rules: they only take files away (ADR 0017).
    pub globs: Option<ignore::overrides::Override>,
    /// See [`walk::ignore_files_for`].
    pub ignore_files: IgnoreFiles,
    pub include_hidden: bool,
    /// Extra gitignore-syntax lines relative to `dir`.
    pub ignores: Vec<String>,
    /// The search stops when this many kept lines have been collected.
    pub max_lines: usize,
    /// Longer lines are cut after this many characters.
    pub max_columns: usize,
    /// How many lines before each kept line are sent as context lines.
    pub before: usize,
    /// How many lines after each kept line are sent as context lines.
    pub after: usize,
    /// How long file items are collected for sorting, counted from `started`.
    pub sort_budget: Duration,
    /// When the request arrived; `millis` in the summary counts from here.
    pub started: Instant,
    /// The replacement template: with it, each kept line that is exact gets the new text of its primary matches.
    pub replace: Option<String>,
    /// When the cap is reached, the search goes on counting kept lines up to this many in all (module docs,
    /// "Counting beyond the cap"); `None`: it stops at the cap.
    pub count_up_to: Option<usize>,
    /// The largest line buffer of a walker thread, in bytes ([`MAX_BUFFER`]).
    pub max_buffer: usize,
}

/// One line of a file. A kept line: `(:n 12 :text "let x = 1;" :spans ((4 5)) :secondary nil :inexact nil)`,
/// with a replacement template and `inexact` nil also `:replacements ("y")`.
/// A context line: `(:n 11 :text "{" :spans nil :secondary nil :inexact nil :context t)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    /// Line number, counted from 1.
    pub n: u64,
    /// The line without its terminator, possibly cut (see `inexact`).
    pub text: String,
    /// Matches of the primary filter: `(START END)` character offsets into `text`, `END` exclusive, ascending.
    /// Empty for a context line, like `secondary`.
    pub spans: Vec<(u32, u32)>,
    /// Matches of the other include line filters outside the primary matches, in the same form.
    pub secondary: Vec<(u32, u32)>,
    /// `text` is not exactly the file's line: it was cut at `max_columns` characters or held invalid UTF-8 or
    /// UTF-16.
    pub inexact: bool,
    /// The line is not kept: it is shown because a kept line is near (module docs, "Context"). Left out of the
    /// Lisp form when false, so a kept line has no `:context`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub context: bool,
    /// Only with a replacement template, on a kept line that is not `inexact`: the new text of each entry of
    /// `spans`, in the same order ([`Filters::replacements`]). Left out of the Lisp form when `None`, so that
    /// without a template the items are as they were before; an empty list is `:replacements nil`. Always empty in a
    /// file with a long line, whatever `spans` has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacements: Option<Vec<String>>,
}

/// A file with kept lines; sent as [`Item::File`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileItem {
    pub path: String,
    pub path_spans: Vec<(u32, u32)>,
    pub mtime: Option<i64>,
    pub long_lines: bool,
    pub lines: Vec<Line>,
}

/// The counts of a finished search; sent as [`Item::Summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub files_searched: usize,
    pub files_matched: usize,
    pub lines: usize,
    pub truncated: bool,
    pub sorted: bool,
    pub millis: u64,
    pub skipped: usize,
    pub long_lines: usize,
    pub total: Option<usize>,
}

/// A stream item. The Lisp shapes are in the module docs of `src/grep/service.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Item {
    /// A file and its kept lines, with their context lines, in ascending line number. There is no item for a
    /// file without kept lines.
    File {
        /// Relative to the search directory, `/`-separated.
        path: String,
        /// The parts of `path` matched by include path filters ([`Filters::path_spans`]).
        path_spans: Vec<(u32, u32)>,
        /// Modification time in milliseconds since the Unix epoch, rounded down, read when the file was opened
        /// for the search; nil if the file system did not tell.
        mtime: Option<i64>,
        /// The file was searched without its lines longer than [`MAX_BUFFER`]; `lines` then has nothing to
        /// replace. Left out of the Lisp form when false.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        long_lines: bool,
        lines: Vec<Line>,
    },
    /// The last item of a search that was not cancelled.
    Summary {
        /// Files that were opened and read without an error: to their end, to the NUL byte that marks them as
        /// binary, or to the line where the cap stopped the search.
        files_searched: usize,
        /// File items sent.
        files_matched: usize,
        /// Kept lines sent, over all file items.
        lines: usize,
        /// The line cap was reached and the search stopped there.
        truncated: bool,
        /// All file items were sent in order of their paths (byte order).
        sorted: bool,
        /// Time from the arrival of the request to this item.
        millis: u64,
        /// Files that could not be opened or read, walk errors (such as unreadable directories) and files whose
        /// path is not valid UTF-8.
        skipped: usize,
        /// Files searched without their lines longer than [`MAX_BUFFER`], with or without kept lines.
        long_lines: usize,
        /// Only with `count_up_to` and `truncated`: the kept lines of the tree, at most `count_up_to`. Left out
        /// of the Lisp form when `None`, so that without counting the summary is as it was before.
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<usize>,
    },
}

impl From<FileItem> for Item {
    fn from(file: FileItem) -> Item {
        let FileItem { path, path_spans, mtime, long_lines, lines } = file;
        Item::File { path, path_spans, mtime, long_lines, lines }
    }
}

impl From<Summary> for Item {
    fn from(summary: Summary) -> Item {
        let Summary { files_searched, files_matched, lines, truncated, sorted, millis, skipped, long_lines, total } =
            summary;
        Item::Summary { files_searched, files_matched, lines, truncated, sorted, millis, skipped, long_lines, total }
    }
}

/// Where a search sends its items. Called from several threads.
pub trait Output: Sync {
    /// Hands over an item; may block while the consumer is slow. False when nobody takes items any more.
    fn send(&self, item: Item) -> bool;
    /// The search is no longer wanted.
    fn is_cancelled(&self) -> bool;
    /// The clock the sort budget is measured with. Tests replace it to decide when the budget is used up.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A search that is ready to run: everything that can be wrong with the request has been checked.
pub struct Search {
    config: Config,
    walker: WalkParallel,
}

impl Search {
    /// Errors: an invalid line in `config.ignores`.
    pub fn new(mut config: Config) -> Result<Search, String> {
        let options = WalkOptions {
            root: config.dir.clone(),
            include_hidden: config.include_hidden,
            ignores: std::mem::take(&mut config.ignores),
            ignore_files: config.ignore_files,
            types: config.types.take(),
        };
        let filters = config.filters.clone();
        let globs = config.globs.take();
        let filter: EntryFilter = Arc::new(move |rel, is_dir| {
            // `rel` is root-relative and `/`-separated, the form the matcher takes.
            if globs.as_ref().is_some_and(|globs| globs.matched(rel, is_dir).is_ignore()) {
                return false;
            }
            if is_dir { !filters.skip_dir(rel) } else { filters.keep_file(rel) }
        });
        let walker = walk::walker(&options, Some(filter))?;
        Ok(Search { config, walker })
    }

    /// Runs the search on the calling thread and the walker's threads and returns when it is over. Sends the
    /// file items and then the summary to `out`. Returns false, without a summary, when the search was
    /// cancelled.
    pub fn run(self, out: &dyn Output) -> bool {
        let Search { config, walker } = self;
        let shared = Shared {
            dir: &config.dir,
            out,
            max_lines: config.max_lines,
            count_beyond: config.count_up_to.map_or(0, |bound| bound.saturating_sub(config.max_lines)),
            max_columns: config.max_columns,
            replace: config.replace.as_deref().map(str::as_bytes),
            before: config.before as u64,
            after: config.after as u64,
            max_buffer: config.max_buffer,
            deadline: config.started.checked_add(config.sort_budget),
            lines: AtomicUsize::new(0),
            beyond: AtomicUsize::new(0),
            files_searched: AtomicUsize::new(0),
            files_matched: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            long_lines: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            truncated: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            pending: Mutex::new(Some(Vec::new())),
        };
        walker.run(|| {
            let mut worker = Worker {
                shared: &shared,
                // Each thread has its own matchers: a shared regex makes the threads contend for its cache.
                filters: config.filters.clone(),
                // From the primary filter's matches; `LineSink` picks what is near a kept line.
                searcher: searcher(config.max_buffer, config.before, config.after),
            };
            Box::new(move |entry| worker.visit(entry))
        });
        if out.is_cancelled() {
            shared.cancel();
        }
        // The walk ended within the budget, or nobody looked at the clock after it: everything goes out sorted.
        let sorted = shared.flush(&mut shared.pending());
        if shared.cancelled.load(Ordering::Relaxed) {
            #[cfg(test)]
            hook::record(&config.dir, hook::Ended::Cancelled(shared.files_searched.load(Ordering::Relaxed)));
            return false;
        }
        let lines = shared.lines.load(Ordering::Relaxed);
        let truncated = shared.truncated.load(Ordering::Relaxed);
        let beyond = shared.beyond.load(Ordering::Relaxed);
        let summary = Summary {
            files_searched: shared.files_searched.load(Ordering::Relaxed),
            files_matched: shared.files_matched.load(Ordering::Relaxed),
            lines,
            truncated,
            sorted,
            millis: config.started.elapsed().as_millis() as u64,
            skipped: shared.skipped.load(Ordering::Relaxed),
            long_lines: shared.long_lines.load(Ordering::Relaxed),
            total: config.count_up_to.filter(|_| truncated).map(|bound| lines.saturating_add(beyond).min(bound)),
        };
        #[cfg(test)]
        hook::record(&config.dir, hook::Ended::Finished(summary.clone()));
        out.send(summary.into())
    }
}

/// What the threads of one search share.
struct Shared<'a> {
    dir: &'a Path,
    out: &'a dyn Output,
    max_lines: usize,
    /// How many kept lines to count beyond the cap: `count_up_to` less `max_lines`; 0 for no counting.
    count_beyond: usize,
    max_columns: usize,
    /// The replacement template.
    replace: Option<&'a [u8]>,
    /// The context distances, as line numbers are counted.
    before: u64,
    after: u64,
    max_buffer: usize,
    /// Until then file items are collected in `pending`.
    /// `None`: never (the budget is beyond what the clock can express).
    deadline: Option<Instant>,
    /// Kept lines of the finished files; never more than `max_lines`.
    lines: AtomicUsize,
    /// While counting beyond the cap: the kept lines of the finished files that were not delivered. May pass
    /// `count_beyond` when threads add at the same time.
    beyond: AtomicUsize,
    files_searched: AtomicUsize,
    /// File items sent.
    files_matched: AtomicUsize,
    skipped: AtomicUsize,
    /// Files searched without their long lines.
    long_lines: AtomicUsize,
    /// The walk is to end: the cap was reached without counting, the count reached its bound, the search was
    /// cancelled, or a thread panicked.
    stop: AtomicBool,
    truncated: AtomicBool,
    cancelled: AtomicBool,
    /// `pending` is `None`; saves the lock at every walk entry.
    streaming: AtomicBool,
    /// The file items collected for sorting; `None` once they were sent. Every send happens under this lock.
    pending: Mutex<Option<Vec<FileItem>>>,
}

impl Shared<'_> {
    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Vec<FileItem>>> {
        // A panic of another thread ends the search anyway; the buffer is still a list of whole items.
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Whether the walk is to end. Asks the output too, for a thread that is inside a file for long.
    fn is_stopped(&self) -> bool {
        if self.out.is_cancelled() {
            self.cancel();
        }
        self.stop.load(Ordering::Relaxed)
    }

    /// Whether a file that has `collected` kept lines may collect another one.
    fn has_room(&self, collected: usize) -> bool {
        self.lines.load(Ordering::Relaxed).saturating_add(collected) < self.max_lines
    }

    /// Whether the search counts kept lines beyond the cap.
    fn counts(&self) -> bool {
        self.count_beyond > 0
    }

    /// Whether `more` kept lines beyond those of the finished files would reach the bound of the count.
    fn bound_reached(&self, more: usize) -> bool {
        self.beyond.load(Ordering::Relaxed).saturating_add(more) >= self.count_beyond
    }

    /// Counts up to `wanted` kept lines of a finished file under the cap and returns how many of them fit. Ends the
    /// search when the cap is reached, unless it counts beyond it.
    fn reserve(&self, wanted: usize) -> usize {
        let max = self.max_lines;
        // `try_update`, the new name, is not in the minimum supported Rust.
        #[allow(deprecated)]
        let before = self
            .lines
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |lines| Some(lines.saturating_add(wanted).min(max)))
            .unwrap_or(max);
        let granted = wanted.min(max.saturating_sub(before));
        if before + granted >= max {
            self.truncated.store(true, Ordering::Relaxed);
            if !self.counts() {
                self.stop.store(true, Ordering::Relaxed);
            }
        }
        granted
    }

    /// Adds `count` kept lines of a finished file that are not delivered to the count beyond the cap. Ends the
    /// search when the count reaches its bound. Nothing without counting.
    fn add_beyond(&self, count: usize) {
        if !self.counts() || count == 0 {
            return;
        }
        let before = self.beyond.fetch_add(count, Ordering::Relaxed);
        if before.saturating_add(count) >= self.count_beyond {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Sends one file item; the caller holds the lock of `pending`.
    fn send(&self, item: FileItem) -> bool {
        if self.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        if !self.out.send(item.into()) {
            self.cancel();
            return false;
        }
        self.files_matched.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Sends the collected items sorted by path, if they were not sent before; returns whether it did.
    fn flush(&self, pending: &mut Option<Vec<FileItem>>) -> bool {
        let Some(mut items) = pending.take() else { return false };
        self.streaming.store(true, Ordering::Relaxed);
        items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        for item in items {
            if !self.send(item) {
                break;
            }
        }
        true
    }

    /// Whether the sort budget is used up.
    fn due(&self) -> bool {
        self.deadline.is_some_and(|deadline| self.out.now() >= deadline)
    }

    /// Called at every walk entry: sends the collected items once the sort budget is used up.
    fn flush_if_due(&self) {
        if !self.streaming.load(Ordering::Relaxed) && self.due() {
            self.flush(&mut self.pending());
        }
    }

    /// Takes a finished file item: collects it while the sort budget lasts, sends it afterwards.
    fn deliver(&self, item: FileItem) {
        let mut pending = self.pending();
        match pending.as_mut() {
            Some(items) => {
                items.push(item);
                if self.due() {
                    self.flush(&mut pending);
                }
            }
            None => {
                self.send(item);
            }
        }
    }
}

/// The searcher of a walker thread, with `before` and `after` context lines.
fn searcher(max_buffer: usize, before: usize, after: usize) -> Searcher {
    searcher_builder(max_buffer, before, after).build()
}

fn searcher_builder(max_buffer: usize, before: usize, after: usize) -> SearcherBuilder {
    let mut builder = SearcherBuilder::new();
    builder
        .binary_detection(BinaryDetection::quit(0))
        // The terminator must be the line matchers' (`filter.rs`), or the searcher refuses the matcher.
        // Lines still end at `\n` only; a `\r` before it belongs to the terminator.
        .line_terminator(LineTerminator::crlf())
        .line_number(true)
        // What does not fit is an error of its file, as a failed read is.
        .heap_limit(Some(max_buffer))
        .before_context(before)
        .after_context(after);
    builder
}

/// Whether a search failed because something did not fit into the searcher's buffer: the searcher's own errors are
/// not the system's.
fn does_not_fit(result: &std::io::Result<()>) -> bool {
    result.as_ref().is_err_and(|err| err.raw_os_error().is_none())
}

/// The state of one walker thread.
struct Worker<'a> {
    shared: &'a Shared<'a>,
    filters: Filters,
    searcher: Searcher,
}

impl Worker<'_> {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> WalkState {
        let shared = self.shared;
        if shared.stop.load(Ordering::Relaxed) {
            return WalkState::Quit;
        }
        if shared.out.is_cancelled() {
            shared.cancel();
            return WalkState::Quit;
        }
        shared.flush_if_due();
        match entry {
            Err(_) => {
                shared.skipped.fetch_add(1, Ordering::Relaxed);
            }
            // Regular files only: no directories, no symbolic links (not `walk::is_file_entry`, the index's rule).
            Ok(entry) if entry.depth() > 0 && entry.file_type().is_some_and(|t| t.is_file()) => {
                match walk::rel_string(shared.dir, entry.path()) {
                    Some(rel) => self.search(entry.path(), rel),
                    None => {
                        shared.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Ok(_) => {}
        }
        if shared.stop.load(Ordering::Relaxed) { WalkState::Quit } else { WalkState::Continue }
    }

    fn search(&mut self, path: &Path, rel: String) {
        let shared = self.shared;
        let Ok(file) = File::open(path) else {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Before the content is read: a change during the search then shows as a newer time on disk.
        let mtime = file.metadata().and_then(|meta| meta.modified()).ok().map(unix_millis);
        let mut long = Vec::new();
        let new_sink = |long| LineSink {
            shared,
            long,
            path,
            utf_16: None,
            filters: &self.filters,
            lines: Vec::new(),
            kept: 0,
            after_end: 0,
            held: VecDeque::new(),
            binary: false,
            full: false,
            // The cap is filled already: nothing of this file can be delivered.
            counting: shared.counts() && !shared.has_room(0),
            counted: 0,
            binary_late: false,
        };
        let mut sink = new_sink(&[]);
        let mut result = self.searcher.search_file(self.filters.primary(), &file, &mut sink);
        if does_not_fit(&result) {
            // Nothing of the first sink was delivered or counted. One searcher at a time: each keeps its buffer.
            self.searcher = searcher(0, 0, 0);
            let text = || (&file).rewind().map(|()| long_lines::text(&file, || shared.is_stopped()));
            let context = (shared.before as usize, shared.after as usize);
            match text().and_then(|text| long_lines::find(text, shared.max_buffer)) {
                Ok((found, len)) => {
                    long = found;
                    // The context lines share the buffer. Without a long line it was they that did not fit.
                    let attempts = [context, (0, 0)];
                    for &(before, after) in &attempts[usize::from(long.is_empty() || context == (0, 0))..] {
                        // One byte more than the longest line, or a last line of that length does not fit.
                        self.searcher = searcher_builder(shared.max_buffer.saturating_add(1), before, after)
                            // `text` has taken the byte order mark off.
                            .bom_sniffing(false)
                            .build();
                        sink = new_sink(&long);
                        result = text().and_then(|text| {
                            let text = long_lines::Without::new(text, &long, len);
                            self.searcher.search_reader(self.filters.primary(), text, &mut sink)
                        });
                        if (before, after) == (0, 0) {
                            // Matches of the primary filter that are not kept: only some of the lines around.
                            sink.lines.retain(|line| !line.context);
                        }
                        if !does_not_fit(&result) || shared.is_stopped() {
                            break;
                        }
                    }
                }
                Err(err) => result = Err(err),
            }
            self.searcher = searcher(shared.max_buffer, context.0, context.1);
            if result.is_err() && shared.is_stopped() {
                return;
            }
        }
        if result.is_err() {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        shared.files_searched.fetch_add(1, Ordering::Relaxed);
        let LineSink { mut lines, kept, binary, full, counted, binary_late, .. } = sink;
        let long_lines = !long.is_empty();
        if long_lines && !binary {
            shared.long_lines.fetch_add(1, Ordering::Relaxed);
        }
        if binary || (kept == 0 && !full) {
            return;
        }
        let granted = shared.reserve(kept);
        if granted < kept {
            truncate_kept(&mut lines, granted);
        }
        if !binary_late {
            shared.add_beyond(kept - granted + counted);
        }
        if lines.is_empty() {
            return;
        }
        let path_spans = self.filters.path_spans(&rel);
        shared.deliver(FileItem { path: rel, path_spans, mtime, long_lines, lines });
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        // A panic in one walker thread reaches the caller of `run` only after the others have ended.
        if std::thread::panicking() {
            self.shared.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Collects the kept lines of one file and the context lines around them.
struct LineSink<'a> {
    shared: &'a Shared<'a>,
    /// The lines that are left out: the searcher sees them empty, and reports them as such.
    long: &'a [LongLine],
    /// The file.
    path: &'a Path,
    /// Whether the file is UTF-16, once [`LineSink::lossy`] had to know.
    utf_16: Option<bool>,
    filters: &'a Filters,
    /// Kept and context lines, in ascending line number. Without a kept line there is none.
    lines: Vec<Line>,
    /// How many of `lines` are kept lines.
    kept: usize,
    /// The number of the last line within reach after a kept line; 0 before the first kept line.
    after_end: u64,
    /// The last lines that are not kept and beyond `after_end`, at most `before` of them: context lines if a
    /// kept line follows closely enough. Copies, since the searcher's buffer moves on.
    held: VecDeque<Line>,
    /// The searcher met a NUL byte.
    binary: bool,
    /// A kept line was left out because of the cap.
    full: bool,
    /// The file is read on beyond the cap: kept lines are only counted, in `counted`, and nothing else is taken.
    counting: bool,
    /// Kept lines found in counting mode.
    counted: usize,
    /// The searcher met a NUL byte in counting mode: the lines collected before stay, nothing is counted.
    binary_late: bool,
}

impl LineSink<'_> {
    /// The searcher met a NUL byte. Once the file is read in counting mode, the lines collected before stay a text
    /// file's: without counting the search would not have read so far.
    fn mark_binary(&mut self) {
        if self.counting { self.binary_late = true } else { self.binary = true }
    }

    /// Whether line `n` is left out.
    fn is_long(&self, n: u64) -> bool {
        self.long.binary_search_by_key(&n, |line| line.n).is_ok()
    }

    /// Counts a kept line in counting mode; whether to read on.
    fn count_kept(&mut self) -> bool {
        self.full = true;
        self.counted += 1;
        !self.shared.bound_reached(self.counted)
    }

    /// Whether `text`, a line that was valid UTF-8, may differ from the file's line: in a file converted from
    /// UTF-16, U+FFFD stands for a surrogate without its other half. (Or for itself; the file is not decoded
    /// again to tell.) The searcher does not say what it converted, so the byte order mark is read again.
    fn lossy(&mut self, text: &str) -> bool {
        text.contains('\u{fffd}') && *self.utf_16.get_or_insert_with(|| is_utf_16(self.path))
    }

    /// The context line `n` from its bytes without the terminator.
    fn context_line(&mut self, n: u64, bytes: &[u8]) -> Line {
        let (whole, shown, inexact) = line_text(bytes, self.shared.max_columns);
        let inexact = inexact || self.lossy(&whole);
        let text = whole[..shown].to_string();
        Line { n, text, spans: Vec::new(), secondary: Vec::new(), inexact, context: true, replacements: None }
    }

    /// Takes line `n`, which is not kept, without its terminator: a context line when a kept line is at most
    /// `after` lines back, otherwise held back for a kept line to come.
    fn candidate(&mut self, n: u64, bytes: &[u8]) {
        let shared = self.shared;
        if n <= self.after_end {
            let line = self.context_line(n, bytes);
            self.lines.push(line);
        } else if shared.before > 0 {
            if self.held.len() as u64 >= shared.before {
                self.held.pop_front();
            }
            let line = self.context_line(n, bytes);
            self.held.push_back(line);
        }
    }
}

impl Sink for LineSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> Result<bool, std::io::Error> {
        let shared = self.shared;
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let bytes = strip_terminator(found.bytes());
        let n = found.line_number().unwrap_or(0);
        if self.is_long(n) {
            return Ok(true);
        }
        if !self.filters.keep_line(bytes) {
            // An ordinary line from here on; the searcher still reports the lines around it.
            if !self.counting {
                self.candidate(n, bytes);
            }
            return Ok(true);
        }
        if self.counting {
            return Ok(self.count_kept());
        }
        if !shared.has_room(self.kept) {
            if shared.counts() {
                self.counting = true;
                return Ok(self.count_kept());
            }
            self.full = true;
            return Ok(false);
        }
        // By line number, whatever the searcher reported. (As it reports the lines right before a match, the
        // `before` lines held are in reach already.)
        self.lines.extend(self.held.drain(..).filter(|held| n.saturating_sub(held.n) <= shared.before));
        self.after_end = n.saturating_add(shared.after);
        let (whole, shown, inexact) = line_text(bytes, shared.max_columns);
        let inexact = inexact || self.lossy(&whole);
        let (mut spans, mut secondary) = (Vec::new(), Vec::new());
        // On the whole line, so that a pattern sees what follows the cut; reported for the part that is sent.
        for Span { start, end, secondary: other } in self.filters.line_spans(&whole, shown) {
            if other { &mut secondary } else { &mut spans }.push((start, end));
        }
        // An inexact line's new text is not known for certain: it was cut or held invalid UTF-8.
        // In a file with a long line nothing can be replaced, so there is none for the spans.
        let replacements = shared.replace.filter(|_| !inexact).map(|template| {
            if self.long.is_empty() { self.filters.replacements(&whole, template) } else { Vec::new() }
        });
        let text = whole[..shown].to_string();
        self.lines.push(Line { n, text, spans, secondary, inexact, context: false, replacements });
        self.kept += 1;
        if shared.has_room(self.kept) {
            return Ok(true);
        }
        // Without counting, the rest of the file is not read.
        self.counting = shared.counts();
        Ok(self.counting)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, std::io::Error> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if self.counting {
            return Ok(true);
        }
        let n = context.line_number().unwrap_or(0);
        if !self.is_long(n) {
            self.candidate(n, strip_terminator(context.bytes()));
        }
        Ok(true)
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> Result<bool, std::io::Error> {
        self.mark_binary();
        Ok(false)
    }

    fn finish(&mut self, _: &Searcher, finish: &SinkFinish) -> Result<(), std::io::Error> {
        if finish.binary_byte_offset().is_some() {
            self.mark_binary();
        }
        Ok(())
    }
}

/// `line` without its terminator: a final `\n`, and a `\r` before that `\n`. A `\r` at the end of a file's last
/// line, with no `\n` after it, is part of the line.
fn strip_terminator(line: &[u8]) -> &[u8] {
    match line.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => line,
    }
}

/// Whether the file starts with a UTF-16 byte order mark; true when that cannot be read any more.
fn is_utf_16(path: &Path) -> bool {
    let mut mark = [0; 2];
    match File::open(path).and_then(|mut file| file.read_exact(&mut mark)) {
        Ok(()) => matches!(mark, [0xff, 0xfe] | [0xfe, 0xff]),
        Err(_) => true,
    }
}

/// Cuts `lines` after its `count`th kept line, so that exactly `count` kept lines remain, each with its context
/// lines before. The context lines after the cut go too, also those within reach of the last kept line that
/// remains: the cap was reached there.
fn truncate_kept(lines: &mut Vec<Line>, count: usize) {
    let end = match count.checked_sub(1) {
        Some(last) => {
            let mut kept = lines.iter().enumerate().filter(|(_, line)| !line.context);
            kept.nth(last).map_or(lines.len(), |(at, _)| at + 1)
        }
        None => 0,
    };
    lines.truncate(end);
}

/// The text of a line: the whole line as UTF-8 (invalid bytes replaced), how many bytes of it are sent (the
/// first `max_columns` characters), and whether what is sent differs from the file's line.
fn line_text(line: &[u8], max_columns: usize) -> (Cow<'_, str>, usize, bool) {
    let (whole, replaced) = match std::str::from_utf8(line) {
        Ok(text) => (Cow::Borrowed(text), false),
        Err(_) => (String::from_utf8_lossy(line), true),
    };
    // A text of at most `max_columns` bytes has at most that many characters.
    let cut = if whole.len() > max_columns { whole.char_indices().nth(max_columns).map(|(at, _)| at) } else { None };
    let shown = cut.unwrap_or(whole.len());
    (whole, shown, replaced || cut.is_some())
}

/// Milliseconds since the Unix epoch, rounded down (also for times before it).
fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_millis() as i64,
        Err(before) => {
            let before = before.duration();
            let millis = before.as_millis() as i64;
            if before.subsec_nanos() % 1_000_000 == 0 { -millis } else { -millis - 1 }
        }
    }
}

/// Lets tests see how the search of a directory ended, which a cancelled stream does not tell them.
#[cfg(test)]
pub(crate) mod hook {
    use super::Summary;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Condvar, LazyLock, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Ended {
        Finished(Summary),
        /// With the number of files searched until then.
        Cancelled(usize),
    }

    type EndedByDir = Mutex<HashMap<PathBuf, Vec<Ended>>>;

    static ENDED: LazyLock<(EndedByDir, Condvar)> = LazyLock::new(Default::default);

    pub(super) fn record(dir: &Path, ended: Ended) {
        let (map, cv) = &*ENDED;
        map.lock().unwrap_or_else(|e| e.into_inner()).entry(dir.to_path_buf()).or_default().push(ended);
        cv.notify_all();
    }

    /// Waits until `count` searches of `dir` have ended and returns how, in the order they ended.
    pub(crate) fn wait(dir: &Path, count: usize, limit: Duration) -> Vec<Ended> {
        let (map, cv) = &*ENDED;
        let deadline = Instant::now() + limit;
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let ended = map.get(dir).cloned().unwrap_or_default();
            let now = Instant::now();
            if ended.len() >= count || now >= deadline {
                return ended;
            }
            map = cv.wait_timeout(map, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::filter::{Case, FilterSpec};
    use crate::grep::service::testing::*;
    use tempfile::TempDir;

    #[test]
    fn terminators_are_stripped() {
        assert_eq!(strip_terminator(b"abc\n"), b"abc");
        assert_eq!(strip_terminator(b"abc\r\n"), b"abc");
        assert_eq!(strip_terminator(b"abc"), b"abc", "the last line of a file may have none");
        assert_eq!(strip_terminator(b"a\rb\r\r\n"), b"a\rb\r", "only one");
        assert_eq!(strip_terminator(b"\n"), b"");
        assert_eq!(strip_terminator(b"abc\r"), b"abc\r", "a carriage return alone ends no line");
        assert_eq!(strip_terminator(b"\r"), b"\r");
        assert_eq!(strip_terminator(b""), b"");
    }

    #[test]
    fn line_text_cuts_by_characters() {
        /// `(whole line, part that is sent, inexact)`.
        fn text(line: &[u8], max_columns: usize) -> (String, String, bool) {
            let (whole, shown, inexact) = line_text(line, max_columns);
            (whole.to_string(), whole[..shown].to_string(), inexact)
        }
        let s = String::from;
        assert_eq!(text(b"abc", 3), (s("abc"), s("abc"), false));
        assert_eq!(text(b"abcd", 3), (s("abcd"), s("abc"), true));
        assert_eq!(text("äöü".as_bytes(), 3), (s("äöü"), s("äöü"), false), "six bytes, three characters");
        assert_eq!(text("äöüß".as_bytes(), 3), (s("äöüß"), s("äöü"), true));
        assert_eq!(text(b"a\xffb", 10), (s("a\u{fffd}b"), s("a\u{fffd}b"), true));
        assert_eq!(text(b"a\xffb", 1), (s("a\u{fffd}b"), s("a"), true));
        assert_eq!(text(b"abc", 0), (s("abc"), s(""), true));
        assert_eq!(text(b"", 0), (s(""), s(""), false));
    }

    #[test]
    fn unix_millis_rounds_down() {
        assert_eq!(unix_millis(UNIX_EPOCH + Duration::from_micros(1_234_567)), 1234);
        assert_eq!(unix_millis(UNIX_EPOCH), 0);
        assert_eq!(unix_millis(UNIX_EPOCH - Duration::from_millis(2)), -2);
        assert_eq!(unix_millis(UNIX_EPOCH - Duration::from_micros(1_500)), -2);
    }

    #[test]
    fn matches_have_line_numbers_and_relative_paths() {
        let t = tree(&[
            ("top.txt", "one\nneedle here\nthree\nlast needle"),
            ("sub/deep/x.txt", "needle\n\nneedle needle\n"),
            ("sub/none.txt", "nothing\n"),
        ]);
        let found = find(t.path(), "needle");
        assert_eq!(found.paths(), ["sub/deep/x.txt", "top.txt"]);
        assert_eq!(found.texts("top.txt"), [(2, "needle here"), (4, "last needle")]);
        assert_eq!(found.texts("sub/deep/x.txt"), [(1, "needle"), (3, "needle needle")]);
        let lines = found.lines("sub/deep/x.txt");
        assert_eq!(lines[0].spans, [(0, 6)]);
        assert_eq!(lines[1].spans, [(0, 6), (7, 13)]);
        assert!(lines.iter().all(|l| l.secondary.is_empty() && !l.inexact));
        assert!(found.files.iter().all(|f| f.path_spans.is_empty()));
    }

    #[test]
    fn a_trailing_slash_on_the_directory_changes_nothing() {
        let t = tree(&[("sub/x.txt", "needle\n")]);
        let mut q = Query::new(t.path(), vec![line("needle")]);
        q.dir.push('/');
        assert_eq!(run(q).paths(), ["sub/x.txt"]);
    }

    #[test]
    fn the_summary_counts() {
        let t = tree(&[("a", "needle\nneedle\n"), ("b", "needle\n"), ("c", "nothing\n"), ("d/e", "")]);
        let summary = find(t.path(), "needle").summary;
        assert_eq!(
            Summary { millis: 0, ..summary },
            Summary {
                files_searched: 4,
                files_matched: 2,
                lines: 3,
                truncated: false,
                sorted: true,
                millis: 0,
                skipped: 0,
                long_lines: 0,
                total: None
            }
        );

        let none = find(t.path(), "absent");
        assert!(none.files.is_empty());
        assert_eq!((none.summary.files_searched, none.summary.files_matched, none.summary.lines), (4, 0, 0));

        let empty = TempDir::new().unwrap();
        let summary = find(empty.path(), "needle").summary;
        assert_eq!((summary.files_searched, summary.files_matched, summary.lines, summary.sorted), (0, 0, 0, true));
    }

    #[test]
    fn mtime_is_the_files_modification_time_in_milliseconds() {
        let t = tree(&[("a", "needle\n")]);
        let modified = std::fs::metadata(t.path().join("a")).unwrap().modified().unwrap();
        let expected = modified.duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        assert!(expected > 1_600_000_000_000);
        assert_eq!(find(t.path(), "needle").file("a").mtime, Some(expected));
    }

    #[test]
    fn positions_are_character_offsets() {
        let t = tree(&[("a", "grüße — needle ≠ needle\nπ=needle\n")]);
        let found = find(t.path(), "needle");
        let lines = found.lines("a");
        // "grüße — " is 8 characters and 12 bytes.
        assert_eq!(lines[0].spans, [(8, 14), (17, 23)]);
        assert_eq!(lines[1].spans, [(2, 8)]);

        let found = find(t.path(), "ße — n");
        assert_eq!(found.lines("a")[0].spans, [(3, 9)]);
    }

    #[test]
    fn primary_and_secondary_matches_are_separate_lists() {
        let t = tree(&[("a", "foo bar baz\nfoo only\nbar foobar\nüfoobarbaz bar\n")]);
        let found = run(Query::new(t.path(), vec![line("foo"), line("bar")]));
        let lines = found.lines("a");
        assert_eq!(found.texts("a"), [(1, "foo bar baz"), (3, "bar foobar"), (4, "üfoobarbaz bar")]);
        assert_eq!((&lines[0].spans[..], &lines[0].secondary[..]), (&[(0, 3)][..], &[(4, 7)][..]));
        assert_eq!((&lines[1].spans[..], &lines[1].secondary[..]), (&[(4, 7)][..], &[(0, 3), (7, 10)][..]));
        assert_eq!(lines[2].spans, [(1, 4)]);
        assert_eq!(lines[2].secondary, [(4, 7), (11, 14)]);

        // The order of the filters decides which one is primary, not which lines are found.
        let swapped = run(Query::new(t.path(), vec![line("bar"), line("foo")]));
        assert_eq!(swapped.texts("a"), found.texts("a"));
        assert_eq!(swapped.lines("a")[0].spans, [(4, 7)]);
        assert_eq!(swapped.lines("a")[0].secondary, [(0, 3)]);
    }

    #[test]
    fn overlapping_secondary_matches_are_clipped_to_the_primary() {
        let t = tree(&[("a", "xx foobar yy\n")]);
        // `oba` overlaps `foo` (3..6) on one side and `bar` on the other.
        let found = run(Query::new(t.path(), vec![line("foo"), line("oba")]));
        let l = &found.lines("a")[0];
        assert_eq!(l.spans, [(3, 6)]);
        assert_eq!(l.secondary, [(6, 8)], "the part inside the primary match is the primary's");

        let found = run(Query::new(t.path(), vec![line("foobar"), line("oba")]));
        let l = &found.lines("a")[0];
        assert_eq!((l.spans.as_slice(), l.secondary.is_empty()), (&[(3, 9)][..], true));
    }

    #[test]
    fn path_spans_show_the_include_path_filters() {
        let t = tree(&[("src/walk.rs", "needle\n"), ("src/wälk/mod.rs", "needle\n"), ("doc/walk.md", "needle\n")]);
        let found = run(Query::new(t.path(), vec![line("needle"), path("/src/"), path(".rs")]));
        assert_eq!(found.paths(), ["src/walk.rs", "src/wälk/mod.rs"]);
        // `/src/` matches the added leading slash, which is not part of the path.
        assert_eq!(found.file("src/walk.rs").path_spans, [(0, 4), (8, 11)]);
        assert_eq!(found.file("src/wälk/mod.rs").path_spans, [(0, 4), (12, 15)], "character offsets");
    }

    #[test]
    fn literal_and_regexp() {
        let t = tree(&[("a", "a.c\nabc\nfn walk_dirs(\nfn walk(\n")]);
        assert_eq!(find(t.path(), "a.c").texts("a"), [(1, "a.c")]);
        assert_eq!(run(Query::new(t.path(), vec![line_re("a.c")])).texts("a"), [(1, "a.c"), (2, "abc")]);
        let found = run(Query::new(t.path(), vec![line_re(r"fn \w+_dirs\($")]));
        assert_eq!(found.texts("a"), [(3, "fn walk_dirs(")]);
        assert_eq!(found.lines("a")[0].spans, [(0, 13)]);
        assert!(find(t.path(), r"\w+").files.is_empty(), "a literal is not a regexp");
    }

    #[test]
    fn the_three_case_rules() {
        let t = tree(&[("a", "Foo\nfoo\nFOO\n")]);
        let search = |pattern: &str, case: Case| {
            let mut q = Query::new(t.path(), vec![line(pattern)]);
            q.case = case;
            let found = run(q);
            found.lines("a").iter().map(|l| l.n).collect::<Vec<_>>()
        };
        assert_eq!(search("foo", Case::Smart), [1, 2, 3]);
        assert_eq!(search("Foo", Case::Smart), [1]);
        assert_eq!(search("foo", Case::Sensitive), [2]);
        assert_eq!(search("FOO", Case::Sensitive), [3]);
        assert_eq!(search("Foo", Case::Insensitive), [1, 2, 3]);

        // The rule applies to every line filter, each with its own pattern under `smart`.
        let mut q = Query::new(t.path(), vec![line("foo"), not_line("FOO")]);
        assert_eq!(run(Query { case: Case::Smart, ..q }).texts("a"), [(1, "Foo"), (2, "foo")]);
        q = Query::new(t.path(), vec![line("foo"), not_line("FOO")]);
        assert!(run(Query { case: Case::Insensitive, ..q }).files.is_empty());
    }

    #[test]
    fn ignore_files_on_and_off() {
        let t = tree(&[
            (".gitignore", "ignored.txt\nbuild/\n"),
            (".ignore", "other.txt\n"),
            ("kept.txt", "needle\n"),
            ("ignored.txt", "needle\n"),
            ("other.txt", "needle\n"),
            ("build/out.txt", "needle\n"),
        ]);
        assert_eq!(find(t.path(), "needle").paths(), ["kept.txt"]);

        let mut q = Query::new(t.path(), vec![line("needle")]);
        q.no_ignore = true;
        assert_eq!(run(q).paths(), ["build/out.txt", "ignored.txt", "kept.txt", "other.txt"]);
    }

    #[test]
    fn hidden_files_on_and_off() {
        let t = tree(&[("seen.txt", "needle\n"), (".hidden.txt", "needle\n"), (".config/x.txt", "needle\n")]);
        assert_eq!(find(t.path(), "needle").paths(), [".config/x.txt", ".hidden.txt", "seen.txt"]);

        let mut q = Query::new(t.path(), vec![line("needle")]);
        q.hidden = false;
        let found = run(q);
        assert_eq!(found.paths(), ["seen.txt"]);
        assert_eq!(found.summary.files_searched, 1);
    }

    #[test]
    fn version_control_directories_are_never_searched() {
        let t = tree(&[
            ("a.txt", "needle\n"),
            (".git/config", "needle\n"),
            ("sub/.git/HEAD", "needle\n"),
            (".hg/store", "needle\n"),
            (".svn/entries", "needle\n"),
            (".jj/repo", "needle\n"),
            // A file of that name is a file like any other.
            ("worktree/.git", "needle\n"),
        ]);
        for no_ignore in [false, true] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            q.no_ignore = no_ignore;
            let found = run(q);
            assert_eq!(found.paths(), ["a.txt", "worktree/.git"], "no-ignore {no_ignore}");
            assert_eq!(found.summary.files_searched, 2);
        }
    }

    #[test]
    fn binary_files_are_skipped() {
        let t = TempDir::new().unwrap();
        write(t.path(), "text.txt", "needle\n");
        write(t.path(), "early.bin", b"\0\x01\x02 needle\nneedle\n");
        // The NUL byte comes after matching lines; those are not reported either.
        write(t.path(), "late.bin", b"needle\nneedle\nmore\0 needle\n");
        let mut large = b"needle\n".repeat(40_000);
        large.extend_from_slice(b"\0\nneedle\n");
        write(t.path(), "large.bin", large);
        let found = find(t.path(), "needle");
        assert_eq!(found.paths(), ["text.txt"]);
        let s = found.summary;
        assert_eq!((s.files_searched, s.files_matched, s.lines, s.skipped, s.truncated), (4, 1, 1, 0, false));
    }

    #[test]
    fn each_filter_kind() {
        let t = tree(&[
            ("src/a.rs", "let needle = 1;\n// needle in a comment\nneedle(x);\n"),
            ("src/b.txt", "needle text\n"),
            ("tests/c.rs", "needle test\n"),
        ]);
        let search = |extra: Vec<FilterSpec>| {
            let mut filters = vec![line("needle")];
            filters.extend(extra);
            run(Query::new(t.path(), filters))
        };
        // include line
        assert_eq!(search(vec![line("let")]).texts("src/a.rs"), [(1, "let needle = 1;")]);
        assert_eq!(search(vec![line("let")]).paths(), ["src/a.rs"]);
        // exclude line
        let found = search(vec![not_line("//")]);
        assert_eq!(found.texts("src/a.rs"), [(1, "let needle = 1;"), (3, "needle(x);")]);
        assert_eq!(found.summary.lines, 4, "dropped lines do not count");
        // include path
        let found = search(vec![path(".rs")]);
        assert_eq!(found.paths(), ["src/a.rs", "tests/c.rs"]);
        assert_eq!(found.summary.files_searched, 2, "path filters apply before a file is opened");
        // exclude path
        assert_eq!(search(vec![not_path(".rs")]).paths(), ["src/b.txt"]);
        assert_eq!(search(vec![not_path("/tests/")]).paths(), ["src/a.rs", "src/b.txt"]);
        // all together
        let found = search(vec![path("/src/"), not_path(".txt"), not_line("//"), line("(")]);
        assert_eq!(found.paths(), ["src/a.rs"]);
        assert_eq!(found.texts("src/a.rs"), [(3, "needle(x);")]);
        // a file whose lines are all dropped gives no item
        assert_eq!(search(vec![not_line("text")]).paths(), ["src/a.rs", "tests/c.rs"]);
    }

    #[cfg(unix)]
    #[test]
    fn an_excluded_directory_is_not_entered() {
        use std::os::unix::fs::PermissionsExt;
        let t = tree(&[("src/a.txt", "needle\n"), ("vendor/b.txt", "needle\n"), ("vendor/locked/c.txt", "needle\n")]);
        let locked = t.path().join("vendor/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&locked).is_ok(); // running as root
        let entered = find(t.path(), "needle");
        let excluded = run(Query::new(t.path(), vec![line("needle"), not_path("/vendor/")]));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(excluded.paths(), ["src/a.txt"]);
        assert_eq!(excluded.summary.files_searched, 1);
        if !readable {
            assert_eq!(entered.paths(), ["src/a.txt", "vendor/b.txt"]);
            assert_eq!(entered.summary.skipped, 1, "the unreadable directory is a walk error");
            assert_eq!(excluded.summary.skipped, 0, "it is not reached below an excluded directory");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_counted_as_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let t = tree(&[("ok.txt", "needle\n"), ("locked.txt", "needle\n")]);
        let locked = t.path().join("locked.txt");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&locked).is_ok() {
            return; // running as root
        }
        let found = find(t.path(), "needle");
        assert_eq!(found.paths(), ["ok.txt"]);
        let s = found.summary;
        assert_eq!((s.files_searched, s.files_matched, s.skipped), (1, 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_not_searched() {
        let t = tree(&[("real/file.txt", "needle\n")]);
        let outside = tree(&[("other.txt", "needle\n")]);
        std::os::unix::fs::symlink("real/file.txt", t.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink("real", t.path().join("dirlink")).unwrap();
        std::os::unix::fs::symlink(outside.path(), t.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("other.txt"), t.path().join("outside.txt")).unwrap();
        std::os::unix::fs::symlink("missing", t.path().join("dangling")).unwrap();
        for no_ignore in [false, true] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            q.no_ignore = no_ignore;
            let found = run(q);
            assert_eq!(found.paths(), ["real/file.txt"], "once, under its real path");
            let s = found.summary;
            assert_eq!((s.files_searched, s.files_matched, s.lines, s.skipped), (1, 1, 1, 0));
        }
    }

    #[test]
    fn long_lines_are_cut_and_inexact() {
        let long = format!("{}needle{}", "ä".repeat(10), "x".repeat(100));
        let t = tree(&[("a", &format!("{long}\nshort needle\n{}needle\n", "é".repeat(14)))]);
        let search = |max_columns: usize| {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            q.max_columns = max_columns;
            run(q)
        };
        let found = search(20);
        let lines = found.lines("a");
        assert_eq!(lines[0].text, format!("{}needlexxxx", "ä".repeat(10)), "20 characters, not 20 bytes");
        assert_eq!((lines[0].spans.as_slice(), lines[0].inexact), (&[(10, 16)][..], true));
        assert_eq!((lines[1].text.as_str(), lines[1].inexact), ("short needle", false));
        // Exactly `max-columns` characters: not cut.
        assert_eq!((lines[2].text.chars().count(), lines[2].inexact), (20, false));
        assert_eq!(lines[2].spans, [(14, 20)]);

        // The cut goes through the match: the position ends at the cut.
        let found = search(12);
        let lines = found.lines("a");
        assert_eq!(lines[0].text, format!("{}ne", "ä".repeat(10)));
        assert_eq!((lines[0].spans.as_slice(), lines[0].inexact), (&[(10, 12)][..], true));
        // The match lies beyond the cut: the line is still a result, without a position.
        let found = search(10);
        assert_eq!(found.lines("a")[0].text, "ä".repeat(10));
        assert!(found.lines("a")[0].spans.is_empty() && found.lines("a")[0].inexact);
        assert_eq!((lines[1].text.as_str(), lines[1].inexact), ("short needle", false));

        assert!(search(500).lines("a").iter().all(|l| !l.inexact));
    }

    #[test]
    fn the_line_filters_see_the_whole_line_of_a_cut_line() {
        let t = tree(&[("a", "needle and far away a marker\nneedle and far away nothing\n")]);
        let mut q = Query::new(t.path(), vec![line("needle"), line("marker")]);
        q.max_columns = 6;
        let found = run(q);
        assert_eq!(found.texts("a"), [(1, "needle")]);
        assert!(found.lines("a")[0].secondary.is_empty());
    }

    #[test]
    fn invalid_utf8_is_replaced_and_inexact() {
        let t = TempDir::new().unwrap();
        write(t.path(), "a", b"caf\xff needle\nclean needle\n\xe4\xf6 needle \xfc\n");
        let found = find(t.path(), "needle");
        let lines = found.lines("a");
        assert_eq!((lines[0].text.as_str(), lines[0].inexact), ("caf\u{fffd} needle", true));
        assert_eq!(lines[0].spans, [(5, 11)]);
        assert_eq!((lines[1].text.as_str(), lines[1].inexact), ("clean needle", false));
        assert_eq!((lines[2].text.as_str(), lines[2].inexact), ("\u{fffd}\u{fffd} needle \u{fffd}", true));
        assert_eq!(lines[2].spans, [(3, 9)]);
    }

    #[test]
    fn crlf_lines_come_without_carriage_return() {
        let t = tree(&[("a", "first needle\r\nsecond\r\nneedle third\r\nlast needle")]);
        let found = find(t.path(), "needle");
        assert_eq!(found.texts("a"), [(1, "first needle"), (3, "needle third"), (4, "last needle")]);
        assert!(found.lines("a").iter().all(|l| !l.inexact));
    }

    #[test]
    fn line_ends_are_the_same_for_every_line_filter() {
        let t = tree(&[
            ("crlf", "a foo\r\nfoo b\r\nfoo\r\nc foo"),
            ("lf", "a foo\nfoo b\nfoo\nc foo"),
            ("mixed", "a foo\r\nfoo b\nfoo\n"),
        ]);
        let ends = [(1, "a foo"), (3, "foo"), (4, "c foo")];
        // As primary filter, which the searcher runs on the file's bytes...
        let found = run(Query::new(t.path(), vec![line_re("foo$")]));
        assert_eq!(found.paths(), ["crlf", "lf", "mixed"]);
        assert_eq!(found.texts("crlf"), ends);
        assert_eq!(found.texts("lf"), ends);
        assert_eq!(found.texts("mixed"), [(1, "a foo"), (3, "foo")]);
        assert_eq!(found.lines("crlf")[0].spans, [(2, 5)]);
        assert!(found.files.iter().flat_map(|f| &f.lines).all(|l| !l.text.contains('\r') && !l.inexact));
        // ...as another include filter...
        let found = run(Query::new(t.path(), vec![line("foo"), line_re("foo$")]));
        assert_eq!(found.texts("crlf"), ends);
        assert_eq!(found.texts("lf"), ends);
        assert_eq!(found.lines("crlf")[0].spans, [(2, 5)]);
        // ...and as exclude filter.
        let not_end = FilterSpec { exclude: true, ..line_re("foo$") };
        let found = run(Query::new(t.path(), vec![line("foo"), not_end]));
        assert_eq!(found.texts("crlf"), [(2, "foo b")]);
        assert_eq!(found.texts("lf"), [(2, "foo b")]);
        assert_eq!(found.texts("mixed"), [(2, "foo b")]);
        // `^` likewise, and what could match a `\r` does not see the one of the line end.
        let found = run(Query::new(t.path(), vec![line_re("^foo")]));
        assert_eq!(found.texts("crlf"), [(2, "foo b"), (3, "foo")]);
        assert_eq!(found.texts("lf"), [(2, "foo b"), (3, "foo")]);
        for pattern in [r"foo\s", "foo.", "foo[^x]"] {
            let found = run(Query::new(t.path(), vec![line_re(pattern)]));
            assert_eq!(found.paths(), ["crlf", "lf", "mixed"], "{pattern}");
            for file in ["crlf", "lf", "mixed"] {
                assert_eq!(found.texts(file), [(2, "foo b")], "{pattern} in {file}");
            }
        }
    }

    /// Searches `dir` with `filters` and the replacement `template`.
    fn replace(dir: &Path, filters: Vec<FilterSpec>, template: &str) -> Found {
        let mut q = Query::new(dir, filters);
        q.replace = Some(template.to_string());
        run(q)
    }

    /// The replacements of the lines of `path`, `None` for a line without them.
    fn replacements<'a>(found: &'a Found, path: &str) -> Vec<Option<Vec<&'a str>>> {
        let lines = found.lines(path);
        lines.iter().map(|l| l.replacements.as_ref().map(|r| r.iter().map(String::as_str).collect())).collect()
    }

    #[test]
    fn without_a_template_lines_have_no_replacements() {
        let t = tree(&[("a", "one\nneedle needle\nthree\n")]);
        let mut q = Query::new(t.path(), vec![line("needle")]);
        (q.before, q.after) = (1, 1);
        let found = run(q);
        assert_eq!(found.marks("a"), "1- 2: 3-");
        assert!(found.lines("a").iter().all(|l| l.replacements.is_none()));
    }

    #[test]
    fn a_template_gives_each_match_of_a_kept_line_its_new_text() {
        let t = tree(&[("a", "let foo_1 = foo_22;\nfoo_3\nnothing\n")]);
        let filters = || vec![line_re(r"foo_(?P<num>\d+)")];
        let found = replace(t.path(), filters(), "bar_$1");
        assert_eq!(replacements(&found, "a"), [Some(vec!["bar_1", "bar_22"]), Some(vec!["bar_3"])]);
        let found = replace(t.path(), filters(), "${1}x|$num|${num}|$0|$$|$9|$1x");
        assert_eq!(
            replacements(&found, "a"),
            [Some(vec!["1x|1|1|foo_1|$||", "22x|22|22|foo_22|$||"]), Some(vec!["3x|3|3|foo_3|$||"])]
        );
        // A literal filter has the whole match only.
        let found = replace(t.path(), vec![line("foo_")], "<$0$1>");
        assert_eq!(replacements(&found, "a"), [Some(vec!["<foo_>", "<foo_>"]), Some(vec!["<foo_>"])]);
        // Touching matches.
        let t = tree(&[("b", "ababab\n")]);
        assert_eq!(replacements(&replace(t.path(), vec![line("ab")], "X"), "b"), [Some(vec!["X", "X", "X"])]);
    }

    #[test]
    fn replacements_with_multibyte_text_and_crlf_lines() {
        let t = tree(&[("a", "grüße — näh ≠ nöh\r\nπ=nüh\r\nlast nah")]);
        let found = replace(t.path(), vec![line_re("n(.)h")], "[$1]");
        let lines = found.lines("a");
        assert_eq!(lines[0].spans, [(8, 11), (14, 17)]);
        assert_eq!(replacements(&found, "a"), [Some(vec!["[ä]", "[ö]"]), Some(vec!["[ü]"]), Some(vec!["[a]"])]);
        assert!(lines.iter().all(|l| !l.inexact && !l.text.contains('\r')));
        // The interpolation sees the line without its terminator, as the matching does.
        let found = replace(t.path(), vec![line_re(r"(\w+)$")], "<$1>");
        assert_eq!(replacements(&found, "a"), [Some(vec!["<nöh>"]), Some(vec!["<nüh>"]), Some(vec!["<nah>"])]);
    }

    #[test]
    fn inexact_and_context_lines_have_no_replacements() {
        let t = TempDir::new().unwrap();
        write(t.path(), "a", b"ctx\nneedle short\ncaf\xff needle\nneedle and a long tail\nctx\n");
        let mut q = Query::new(t.path(), vec![line("needle")]);
        (q.before, q.after, q.max_columns) = (1, 1, 15);
        q.replace = Some("pin".to_string());
        let found = run(q);
        assert_eq!(found.marks("a"), "1- 2: 3: 4: 5-");
        let inexact: Vec<bool> = found.lines("a").iter().map(|l| l.inexact).collect();
        assert_eq!(inexact, [false, false, true, true, false]);
        assert_eq!(replacements(&found, "a"), [None, Some(vec!["pin"]), None, None, None]);
        // The cut line and the one with invalid UTF-8 still have their spans.
        assert_eq!(found.lines("a")[2].spans, [(5, 11)]);
        assert_eq!(found.lines("a")[3].spans, [(0, 6)]);
    }

    #[test]
    fn replacements_and_spans_match_on_every_kept_exact_line() {
        let t = tree(&[
            ("a", "foo bar foo\nbar foofoo\nfoo\nbar baz\nüfoobarfoo bar\n"),
            ("b", "baab\naa b a\nb\n"),
            ("c", "ä→foo ö foo\nfoo foo foo bar\n"),
        ]);
        let check = |filters: Vec<FilterSpec>| {
            let found = replace(t.path(), filters, "$0!");
            assert!(found.summary.lines > 0);
            for file in &found.files {
                for l in file.lines.iter().filter(|l| !l.context && !l.inexact) {
                    let new = l.replacements.as_ref().expect("replacements on an exact kept line");
                    assert_eq!(new.len(), l.spans.len(), "{}:{} {:?}", file.path, l.n, l.text);
                    let chars: Vec<char> = l.text.chars().collect();
                    for (&(start, end), new) in l.spans.iter().zip(new) {
                        let old: String = chars[start as usize..end as usize].iter().collect();
                        assert_eq!(&format!("{old}!"), new, "{}:{}", file.path, l.n);
                    }
                }
            }
        };
        check(vec![line("foo")]);
        check(vec![line("foo"), line("bar")]);
        check(vec![line_re("o+"), line("f"), not_line("baz")]);
        check(vec![line_re("a*")]);
        check(vec![line_re(r"\bfoo|bar\b"), line_re("[äü]")]);
    }

    #[test]
    fn a_carriage_return_inside_a_line_stays_in_the_text() {
        let t = tree(&[("a", "one\rneedle two\nthree needle\rfour\n\rneedle\n")]);
        let found = find(t.path(), "needle");
        assert_eq!(found.texts("a"), [(1, "one\rneedle two"), (2, "three needle\rfour"), (3, "\rneedle")]);
        assert_eq!(found.lines("a")[0].spans, [(4, 10)]);
        assert!(found.lines("a").iter().all(|l| !l.inexact));
        // The other line filters still see the whole line.
        let found = run(Query::new(t.path(), vec![line("needle"), line("four")]));
        assert_eq!(found.texts("a"), [(2, "three needle\rfour")]);
        let found = run(Query::new(t.path(), vec![line("needle"), not_line("one")]));
        assert_eq!(found.lines("a").len(), 2);
    }

    #[test]
    fn utf16_with_a_byte_order_mark_is_found() {
        let text = "erste Zeile\r\nhällo needle\r\n";
        let mut le = vec![0xff, 0xfe];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xfe, 0xff];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        let mut utf8 = vec![0xef, 0xbb, 0xbf];
        utf8.extend_from_slice("needle first\n".as_bytes());
        let t = TempDir::new().unwrap();
        write(t.path(), "le.txt", le);
        write(t.path(), "be.txt", be);
        write(t.path(), "bom8.txt", utf8);
        let found = find(t.path(), "needle");
        assert_eq!(found.paths(), ["be.txt", "bom8.txt", "le.txt"]);
        for file in ["le.txt", "be.txt"] {
            assert_eq!(found.texts(file), [(2, "hällo needle")]);
            assert_eq!(found.lines(file)[0].spans, [(6, 12)]);
            assert!(!found.lines(file)[0].inexact);
        }
        // The UTF-8 mark is not part of the text.
        assert_eq!(found.texts("bom8.txt"), [(1, "needle first")]);
        assert_eq!(found.lines("bom8.txt")[0].spans, [(0, 6)]);
    }

    #[test]
    fn positions_of_a_cut_line_come_from_the_whole_line() {
        let t = tree(&[("a", "xxfoo yy foo\nab cd ef\nab cdef\näö foo ü foo\n")]);
        let search = |pattern: &str, max_columns: usize| {
            let mut q = Query::new(t.path(), vec![line_re(pattern)]);
            q.max_columns = max_columns;
            run(q)
        };
        // `$` is the end of the line, not of the text that is sent: the real match is at column 9.
        let found = search("foo$", 5);
        let l = &found.lines("a")[0];
        assert_eq!((l.n, l.text.as_str(), l.spans.is_empty(), l.inexact), (1, "xxfoo", true, true));
        // Non-ASCII text before the cut; the second match crosses it.
        let l = &found.lines("a")[1];
        assert_eq!((l.n, l.text.as_str(), l.inexact), (4, "äö fo", true));
        assert!(l.spans.is_empty(), "`foo$` is the second foo, beyond the cut");
        let found = search("foo", 9);
        let l = &found.lines("a")[1];
        assert_eq!((l.text.as_str(), l.spans.as_slice()), ("äö foo ü ", &[(3, 6)][..]));
        let found = search("foo", 11);
        let l = &found.lines("a")[1];
        assert_eq!((l.text.as_str(), l.spans.as_slice()), ("äö foo ü fo", &[(3, 6), (9, 11)][..]));
        // A greedy match up to the end of the line.
        let found = search(r"\w+$", 5);
        assert_eq!(found.texts("a"), [(1, "xxfoo"), (2, "ab cd"), (3, "ab cd"), (4, "äö fo")]);
        let spans: Vec<&[(u32, u32)]> = found.lines("a").iter().map(|l| l.spans.as_slice()).collect();
        assert_eq!(spans, [&[][..], &[][..], &[(3, 5)][..], &[][..]], "only the match that crosses the cut");
    }

    #[test]
    fn a_carriage_return_at_the_end_of_the_file_is_text() {
        let t = tree(&[("a", "first\r\none needle\r")]);
        let found = find(t.path(), "needle");
        assert_eq!(found.texts("a"), [(2, "one needle\r")]);
        assert!(!found.lines("a")[0].inexact);
        assert_eq!(found.lines("a")[0].spans, [(4, 10)]);
    }

    #[test]
    fn regexp_exclude_path_filters_do_not_prune_directories() {
        let t = tree(&[
            ("src/a.rs", "needle\n"),
            ("src/sub/b.rs", "needle\n"),
            ("top", "needle\n"),
            ("dir/x.y", "needle\n"),
        ]);
        let search = |pattern: &str| {
            let exclude = FilterSpec { regexp: true, ..not_path(pattern) };
            run(Query::new(t.path(), vec![line("needle"), exclude]))
        };
        // Files directly in `src`: the pattern matches `/src/`, but not the files further down.
        assert_eq!(search("^/src/[^/]*$").paths(), ["dir/x.y", "src/sub/b.rs", "top"]);
        // Paths without a dot: `/dir/` is one, `/dir/x.y` is not.
        assert_eq!(search("^[^.]*$").paths(), ["dir/x.y", "src/a.rs", "src/sub/b.rs"]);
        // No file path ends in a slash.
        assert_eq!(search("/$").paths(), ["dir/x.y", "src/a.rs", "src/sub/b.rs", "top"]);
        // What a regexp does exclude, it excludes file by file.
        let found = search("^/src/");
        assert_eq!(found.paths(), ["dir/x.y", "top"]);
        assert_eq!(found.summary.files_searched, 2, "not opened");
        // A literal still excludes, and prunes (`an_excluded_directory_is_not_entered`).
        let found = run(Query::new(t.path(), vec![line("needle"), not_path("/src/")]));
        assert_eq!(found.paths(), ["dir/x.y", "top"]);
    }

    /// An [`Output`] that records what it is sent, can refuse a send, and has a clock of its own: the time
    /// stands still at `started` until `late_after` walk entries have been visited, then it is an hour later.
    struct Mock {
        started: Instant,
        sent: Mutex<Vec<Item>>,
        /// Calls of `send`, refused ones included.
        sends: AtomicUsize,
        /// The first send to refuse, counted from 0; that one and all later ones fail.
        fail_at: usize,
        entries: AtomicUsize,
        late_after: usize,
        late: AtomicBool,
    }

    impl Mock {
        fn new(fail_at: usize, late_after: usize) -> Mock {
            Mock {
                started: Instant::now(),
                sent: Mutex::new(Vec::new()),
                sends: AtomicUsize::new(0),
                fail_at,
                entries: AtomicUsize::new(0),
                late_after,
                late: AtomicBool::new(false),
            }
        }

        /// Searches `dir` for `needle` with `sort_budget` on the mock's clock; the result of [`Search::run`].
        fn run(&self, dir: &Path, sort_budget: Duration) -> bool {
            let filters = Filters::compile(&[line("needle")], Case::Smart).unwrap();
            let config = Config {
                dir: dir.to_path_buf(),
                filters,
                types: None,
                globs: None,
                ignore_files: IgnoreFiles::All,
                include_hidden: true,
                ignores: Vec::new(),
                max_lines: usize::MAX,
                max_columns: 500,
                before: 0,
                after: 0,
                sort_budget,
                started: self.started,
                replace: None,
                count_up_to: None,
                max_buffer: MAX_BUFFER,
            };
            Search::new(config).unwrap().run(self)
        }

        fn paths(&self) -> Vec<String> {
            let sent = self.sent.lock().unwrap();
            sent.iter()
                .filter_map(|item| if let Item::File { path, .. } = item { Some(path.clone()) } else { None })
                .collect()
        }

        fn summary(&self) -> Option<Item> {
            self.sent.lock().unwrap().iter().find(|item| matches!(item, Item::Summary { .. })).cloned()
        }
    }

    impl Output for Mock {
        fn send(&self, item: Item) -> bool {
            if self.sends.fetch_add(1, Ordering::SeqCst) >= self.fail_at {
                return false;
            }
            self.sent.lock().unwrap().push(item);
            true
        }

        fn is_cancelled(&self) -> bool {
            // Asked once per walk entry, before the entry is looked at.
            if self.entries.fetch_add(1, Ordering::SeqCst) + 1 >= self.late_after {
                self.late.store(true, Ordering::SeqCst);
            }
            false
        }

        fn now(&self) -> Instant {
            if self.late.load(Ordering::SeqCst) { self.started + Duration::from_secs(3600) } else { self.started }
        }
    }

    fn threads() -> usize {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }

    /// When the clock of [`Mock`] jumps for a tree of [`many`], so that at least `files` files were collected
    /// before: of the entries visited until then, at most one per other thread is unfinished, and 17 are
    /// directories.
    fn late_after(files: usize) -> usize {
        threads() + 17 + files
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn the_sort_budget_runs_out_during_the_walk() {
        let t = many(400, 1);
        let mock = Mock::new(usize::MAX, late_after(50));
        assert!(mock.run(t.path(), SECOND));
        let paths = mock.paths();
        // Nothing lost, nothing twice.
        let mut all = paths.clone();
        all.sort_unstable();
        all.dedup();
        assert_eq!((paths.len(), all.len()), (400, 400));
        // What was collected until then came first, sorted.
        assert!(paths[..50].is_sorted(), "{:?}", &paths[..50]);
        let sent = mock.sent.lock().unwrap();
        assert_eq!(sent.len(), 401);
        let Some(Item::Summary { files_matched, lines, sorted, truncated, .. }) = sent.last() else {
            panic!("the last item is not a summary: {:?}", sent.last())
        };
        assert_eq!((*files_matched, *lines, *sorted, *truncated), (400, 400, false, false));
    }

    #[test]
    fn a_search_within_the_budget_sends_everything_sorted_at_the_end() {
        let t = many(400, 1);
        let mock = Mock::new(usize::MAX, usize::MAX);
        assert!(mock.run(t.path(), SECOND));
        let paths = mock.paths();
        assert_eq!(paths.len(), 400);
        assert!(paths.is_sorted());
        assert!(matches!(mock.summary(), Some(Item::Summary { sorted: true, files_matched: 400, .. })));
        // A budget beyond what the clock can add up never runs out.
        let mock = Mock::new(usize::MAX, 1);
        assert!(mock.run(t.path(), Duration::MAX));
        assert!(mock.paths().is_sorted());
        assert!(matches!(mock.summary(), Some(Item::Summary { sorted: true, files_matched: 400, .. })));
    }

    #[test]
    fn a_refused_send_ends_the_search_without_a_summary() {
        let t = many(400, 1);
        // While items are streamed as found (no budget)...
        let streaming = Mock::new(10, usize::MAX);
        assert!(!streaming.run(t.path(), Duration::ZERO));
        // ...while the collected items are sent during the walk...
        let mid_walk = Mock::new(10, late_after(50));
        assert!(!mid_walk.run(t.path(), SECOND));
        // ...and while they are sent after it.
        let at_the_end = Mock::new(10, usize::MAX);
        assert!(!at_the_end.run(t.path(), SECOND));
        for (what, mock) in [("streaming", &streaming), ("mid-walk", &mid_walk), ("at the end", &at_the_end)] {
            assert_eq!(mock.paths().len(), 10, "{what}");
            assert!(mock.summary().is_none(), "{what}");
            assert_eq!(mock.sends.load(Ordering::SeqCst), 11, "{what}: nothing is sent after the refusal");
        }
        assert!(mid_walk.paths().is_sorted() && at_the_end.paths().is_sorted());
        // The walk was left early.
        assert!(streaming.entries.load(Ordering::SeqCst) < 400);
    }

    /// `files` files in 16 directories, each with `lines` matching lines.
    fn many(files: usize, lines: usize) -> TempDir {
        let t = TempDir::new().unwrap();
        for d in 0..16 {
            std::fs::create_dir(t.path().join(format!("d{d:02}"))).unwrap();
        }
        let content: String = (1..=lines).map(|n| format!("needle {n}\n")).collect();
        for i in 0..files {
            std::fs::write(t.path().join(format!("d{:02}/f{i:04}", i % 16)), &content).unwrap();
        }
        t
    }

    #[test]
    fn the_line_cap_is_exact_with_many_files() {
        let t = many(2000, 3);
        for (max_lines, sort_budget_ms) in [(50, 0), (50, 60_000), (1, 0), (500, 0), (1000, 60_000)] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            q.max_lines = max_lines;
            q.sort_budget_ms = sort_budget_ms;
            let found = run(q);
            let what = format!("max-lines {max_lines}, budget {sort_budget_ms}: {:?}", found.summary);
            assert_eq!(found.total_lines(), max_lines, "{what}");
            assert_eq!(found.summary.lines, max_lines, "{what}");
            assert!(found.summary.truncated, "{what}");
            assert_eq!(found.summary.files_matched, found.files.len(), "{what}");
            assert!(found.summary.files_searched < 2000, "the walk stops: {what}");
            assert!(found.files.iter().all(|f| !f.lines.is_empty()), "{what}");
            // A file that does not fit as a whole gives its first lines.
            for file in &found.files {
                let numbers: Vec<u64> = file.lines.iter().map(|l| l.n).collect();
                assert_eq!(numbers, (1..=numbers.len() as u64).collect::<Vec<_>>(), "{what}");
            }
        }
    }

    #[test]
    fn the_line_cap_within_one_file() {
        let t = many(1, 100);
        let search = |max_lines: usize| {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            q.max_lines = max_lines;
            run(q)
        };
        let found = search(7);
        assert_eq!(found.lines("d00/f0000").iter().map(|l| l.n).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!((found.summary.lines, found.summary.truncated), (7, true));

        let found = search(101);
        assert_eq!((found.summary.lines, found.summary.truncated), (100, false));
        // Reaching the cap exactly counts as reaching it.
        let found = search(100);
        assert_eq!((found.summary.lines, found.summary.truncated), (100, true));

        let found = search(0);
        assert!(found.files.is_empty());
        assert_eq!((found.summary.lines, found.summary.truncated), (0, true));
    }

    #[test]
    fn dropped_lines_do_not_count_for_the_cap() {
        let t = tree(&[("a", "needle x\nneedle x\nneedle x\nneedle y\nneedle x\nneedle y\nneedle y\n")]);
        let mut q = Query::new(t.path(), vec![line("needle"), not_line("x")]);
        q.max_lines = 2;
        let found = run(q);
        assert_eq!(found.texts("a"), [(4, "needle y"), (6, "needle y")]);
        assert!(found.summary.truncated);
    }

    /// Searches `dir` for `needle` with a cap and a bound for the count beyond it.
    fn counted(dir: &Path, max_lines: usize, count_up_to: Option<usize>) -> Found {
        let mut q = Query::new(dir, vec![line("needle")]);
        (q.max_lines, q.count_up_to) = (max_lines, count_up_to);
        run(q)
    }

    #[test]
    fn the_count_beyond_the_cap_gives_the_total() {
        // 30 kept lines in 10 files.
        let t = many(10, 3);
        for sort_budget_ms in [0, 60_000] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            (q.max_lines, q.count_up_to, q.sort_budget_ms) = (10, Some(100), sort_budget_ms);
            let found = run(q);
            let s = &found.summary;
            assert_eq!((s.lines, s.truncated, s.total), (10, true, Some(30)), "budget {sort_budget_ms}: {s:?}");
            assert_eq!(found.total_lines(), 10, "nothing more is sent: {s:?}");
            assert_eq!(s.files_searched, 10, "the whole tree is walked: {s:?}");
            for file in &found.files {
                let numbers: Vec<u64> = file.lines.iter().map(|l| l.n).collect();
                assert_eq!(numbers, (1..=numbers.len() as u64).collect::<Vec<_>>(), "{s:?}");
            }
        }
        // Exactly as many as the bound: still exact.
        assert_eq!(counted(t.path(), 10, Some(30)).summary.total, Some(30));
    }

    #[test]
    fn the_bound_stops_the_count() {
        let t = many(2000, 1);
        let all = counted(t.path(), 10, Some(100_000));
        assert_eq!((all.summary.total, all.summary.files_searched), (Some(2000), 2000));
        let bounded = counted(t.path(), 10, Some(20));
        let s = &bounded.summary;
        assert_eq!((s.lines, s.truncated, s.total), (10, true, Some(20)), "{s:?}");
        assert_eq!(bounded.total_lines(), 10);
        assert!(s.files_searched < 2000, "the walk stops: {s:?}");
        // Also inside one file.
        let t = many(1, 1000);
        let found = counted(t.path(), 10, Some(20));
        assert_eq!((found.summary.lines, found.summary.total), (10, Some(20)));
    }

    #[test]
    fn the_rest_of_the_file_that_fills_the_cap_is_counted_and_dropped_lines_are_not() {
        let t = many(1, 100);
        let found = counted(t.path(), 7, Some(1000));
        assert_eq!(found.lines("d00/f0000").iter().map(|l| l.n).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!((found.summary.lines, found.summary.truncated, found.summary.total), (7, true, Some(100)));

        let t = tree(&[
            ("a", "needle x\nneedle x\nneedle x\nneedle y\nneedle x\nneedle y\nneedle y\n"),
            ("b", "needle x\nneedle y\nnothing y\nneedle y\n"),
        ]);
        let mut q = Query::new(t.path(), vec![line("needle"), not_line("x")]);
        (q.max_lines, q.count_up_to) = (2, Some(100));
        let found = run(q);
        assert_eq!(found.total_kept(), 2);
        assert_eq!((found.summary.lines, found.summary.truncated, found.summary.total), (2, true, Some(5)));
    }

    #[test]
    fn context_lines_do_not_count_for_the_total() {
        let t = tree(&[("a", &numbered(14, &[2, 5, 8, 11])), ("b", &numbered(30, &[10, 20]))]);
        for (before, after) in [(0, 0), (1, 1), (3, 0), (0, 3), (50, 50)] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            (q.before, q.after, q.max_lines, q.count_up_to) = (before, after, 2, Some(100));
            let found = run(q);
            let what = format!("{before}/{after}: {:?}", found.summary);
            assert_eq!(found.total_kept(), 2, "{what}");
            assert_eq!(found.summary.total, Some(6), "{what}");
        }
        // What is sent is what is sent without counting.
        let t = tree(&[("a", &numbered(14, &[2, 5, 8, 11]))]);
        let search = |count_up_to: Option<usize>| {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            (q.before, q.after, q.max_lines, q.count_up_to) = (1, 1, 2, count_up_to);
            run(q)
        };
        let (with, without) = (search(Some(100)), search(None));
        assert_eq!(with.marks("a"), "1- 2: 3- 4- 5:");
        assert_eq!(with.files, without.files);
        assert_eq!((with.summary.total, without.summary.total), (Some(4), None));
    }

    #[test]
    fn without_count_or_truncation_there_is_no_total() {
        let t = many(10, 3);
        let found = counted(t.path(), 10, None);
        assert_eq!((found.summary.truncated, found.summary.total), (true, None));
        let found = counted(t.path(), 100, Some(1000));
        assert_eq!((found.summary.lines, found.summary.truncated, found.summary.total), (30, false, None));
        let found = counted(t.path(), 30, Some(1000));
        assert_eq!((found.summary.truncated, found.summary.total), (true, Some(30)), "the cap reached exactly");
    }

    #[test]
    fn a_bound_at_or_below_the_cap_counts_nothing_beyond_it() {
        let t = many(400, 1);
        for count_up_to in [0, 5, 10] {
            let found = counted(t.path(), 10, Some(count_up_to));
            let s = &found.summary;
            assert_eq!((s.lines, s.truncated, s.total), (10, true, Some(count_up_to)), "{s:?}");
            assert!(s.files_searched < 400, "the search stops at the cap: {s:?}");
        }
        let found = counted(t.path(), 0, Some(50));
        assert_eq!((found.summary.lines, found.summary.total), (0, Some(50)));
        assert!(found.files.is_empty());
    }

    #[test]
    fn binary_files_count_nothing_beyond_the_cap() {
        let t = TempDir::new().unwrap();
        write(t.path(), "text.txt", "needle\nneedle\n");
        write(t.path(), "early.bin", b"\0\x01\x02 needle\nneedle\n");
        write(t.path(), "late.bin", b"needle\nneedle\nmore\0 needle\n");
        let found = counted(t.path(), 1, Some(100));
        assert_eq!((found.summary.lines, found.summary.total), (1, Some(2)));

        // A file that fills the cap before its NUL byte is read gives the same lines as without counting.
        let t = TempDir::new().unwrap();
        let mut late = b"needle 1\nneedle 2\n".to_vec();
        late.extend(std::iter::repeat_n(&b"filler line\n"[..], 30_000).flatten());
        late.extend_from_slice(b"needle 3\nnul\0\n");
        write(t.path(), "late.bin", &late);
        let without = counted(t.path(), 1, None);
        let with = counted(t.path(), 1, Some(100));
        assert_eq!(without.texts("late.bin"), [(1, "needle 1")]);
        assert_eq!(with.texts("late.bin"), without.texts("late.bin"));
        assert_eq!((with.summary.truncated, with.summary.total), (true, Some(1)));
    }

    #[test]
    fn a_file_that_the_bound_stops_in_counts_as_text() {
        // The bound is reached within the first 64 KiB, and a NUL byte comes long after: a file that is read on
        // after the bound would be binary and add nothing beyond the cap.
        let t = TempDir::new().unwrap();
        let mut content: Vec<u8> = (1..=1000).flat_map(|n| format!("needle {n}\n").into_bytes()).collect();
        content.extend(std::iter::repeat_n(&b"filler line\n"[..], 30_000).flatten());
        content.extend_from_slice(b"nul\0\n");
        write(t.path(), "f", &content);
        let found = counted(t.path(), 5, Some(20));
        assert_eq!((found.summary.lines, found.summary.truncated, found.summary.total), (5, true, Some(20)));
        let numbers: Vec<u64> = found.lines("f").iter().map(|l| l.n).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5]);
    }

    #[cfg(unix)]
    #[test]
    fn kept_lines_without_room_count_beyond_the_cap() {
        // A file collects kept lines while the cap has room; other threads fill the cap before the file ends.
        // The file is a FIFO, so the test decides when that happens: the write of the filler returns only after
        // the searcher has read, and so handled, the lines in front of it.
        let t = TempDir::new().unwrap();
        let fifo = t.path().join("f");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let out = CancelAfterFirstItem::default();
        let shared = Shared {
            dir: t.path(),
            out: &out,
            max_lines: 5,
            count_beyond: 15,
            max_columns: 500,
            replace: None,
            before: 0,
            after: 0,
            max_buffer: MAX_BUFFER,
            deadline: None,
            lines: AtomicUsize::new(0),
            beyond: AtomicUsize::new(0),
            files_searched: AtomicUsize::new(0),
            files_matched: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            long_lines: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            truncated: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            pending: Mutex::new(Some(Vec::new())),
        };
        let mut worker = Worker {
            shared: &shared,
            filters: Filters::compile(&[line("needle")], Case::Smart).unwrap(),
            searcher: SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(0))
                .line_terminator(LineTerminator::crlf())
                .line_number(true)
                .build(),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| worker.search(&fifo, "f".to_string()));
            let mut writer = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
            let mut content = b"needle 1\nneedle 2\nneedle 3\n".to_vec();
            content.extend(std::iter::repeat_n(&b"filler line\n"[..], 20_000).flatten());
            std::io::Write::write_all(&mut writer, &content).unwrap();
            // One line of room is left for the file's three kept lines.
            shared.lines.store(4, Ordering::Relaxed);
        });
        assert_eq!(shared.lines.load(Ordering::Relaxed), 5);
        assert_eq!(shared.beyond.load(Ordering::Relaxed), 2, "the two kept lines that did not fit");
        let pending = shared.pending();
        let items = pending.as_ref().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].lines.len(), 1);
    }

    /// An [`Output`] that cancels the search once it has been sent a file item.
    #[derive(Default)]
    struct CancelAfterFirstItem {
        sent: Mutex<Vec<Item>>,
        cancelled: AtomicBool,
        /// How often the search asked after the cancellation.
        asked_after: AtomicUsize,
    }

    impl Output for CancelAfterFirstItem {
        fn send(&self, item: Item) -> bool {
            self.sent.lock().unwrap().push(item);
            self.cancelled.store(true, Ordering::SeqCst);
            true
        }

        fn is_cancelled(&self) -> bool {
            let cancelled = self.cancelled.load(Ordering::SeqCst);
            if cancelled {
                self.asked_after.fetch_add(1, Ordering::SeqCst);
            }
            cancelled
        }
    }

    /// The search of `dir` that the tests of the line buffer start from: its limit is `max_buffer`.
    fn limited(dir: &Path, filters: &[FilterSpec], max_buffer: usize) -> Config {
        Config {
            dir: dir.to_path_buf(),
            filters: Filters::compile(filters, Case::Smart).unwrap(),
            types: None,
            globs: None,
            ignore_files: IgnoreFiles::All,
            include_hidden: true,
            ignores: Vec::new(),
            max_lines: usize::MAX,
            max_columns: 500,
            before: 0,
            after: 0,
            sort_budget: Duration::from_secs(60),
            started: Instant::now(),
            replace: None,
            count_up_to: None,
            max_buffer,
        }
    }

    /// Runs the search to its end.
    fn found(config: Config) -> Found {
        let out = Mock::new(usize::MAX, usize::MAX);
        assert!(Search::new(config).unwrap().run(&out));
        Found::from_items(out.sent.into_inner().unwrap())
    }

    /// `(files_searched, skipped, long_lines, lines)`.
    fn counts(found: &Found) -> (usize, usize, usize, usize) {
        let s = &found.summary;
        (s.files_searched, s.skipped, s.long_lines, s.lines)
    }

    #[test]
    fn a_line_beyond_the_buffer_is_left_out_and_the_others_are_searched() {
        let t = tree(&[("a/first.txt", "needle\n"), ("z/last.txt", "needle\n")]);
        let long = |len: usize| format!("needle\n{} needle\nneedle\n", "x".repeat(len));
        write(t.path(), "b/fits.txt", long(100 << 10));
        // More of them than threads, so that every thread goes on after one.
        for n in 0..2 * threads() {
            write(t.path(), &format!("b/huge{n}.txt"), long(300 << 10));
            write(t.path(), &format!("c/{n}.txt"), "needle\n");
        }
        let found = found(limited(t.path(), &[line("needle")], 256 << 10));
        assert_eq!(found.files.len(), 3 + 4 * threads(), "{:?}", found.paths());
        for file in &found.files {
            let huge = file.path.contains("huge");
            assert_eq!(file.long_lines, huge, "{}", file.path);
            if huge {
                assert_eq!(found.texts(&file.path), [(1, "needle"), (3, "needle")]);
            }
        }
        assert_eq!(counts(&found), (3 + 4 * threads(), 0, 2 * threads(), 2 + 3 + 6 * threads()));
        assert!(!found.summary.truncated);
    }

    #[test]
    fn the_lines_around_long_lines_are_as_in_a_file_with_empty_ones() {
        const LIMIT: usize = 1000;
        let text = |lines: &[String], end: &str, last: bool| lines.join(end) + if last { end } else { "" };
        let utf16 = |text: &str, unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xfeff).chain(text.encode_utf16()).flat_map(unit).collect()
        };
        let encode = |encoding: &str, text: &str| match encoding {
            "utf-8" => text.as_bytes().to_vec(),
            "bom" => format!("\u{feff}{text}").into_bytes(),
            "le" => utf16(text, u16::to_le_bytes),
            _ => utf16(text, u16::to_be_bytes),
        };
        for long in [&[1][..], &[2], &[5], &[9], &[12], &[1, 2, 3], &[4, 6, 12], &[1, 7, 11, 12]] {
            let lines = |long_line: &str| -> Vec<String> {
                let line = |n| match n {
                    _ if long.contains(&n) => long_line.to_string(),
                    3 | 6 | 7 | 12 => format!("größe {n} needle ü needle"),
                    _ => format!("plain ö {n}"),
                };
                (1..=12).map(line).collect()
            };
            // Of several times the buffer, with matches in every part.
            let (with, without) = (lines(&"needle ü ".repeat(500)), lines(""));
            let t = TempDir::new().unwrap();
            for encoding in ["utf-8", "bom", "le", "be"] {
                for (name, end, last) in
                    [("lf", "\n", true), ("lf-open", "\n", false), ("crlf", "\r\n", true), ("crlf-open", "\r\n", false)]
                {
                    write(t.path(), &format!("long/{encoding}-{name}"), encode(encoding, &text(&with, end, last)));
                    write(t.path(), &format!("empty/{encoding}-{name}"), encode(encoding, &text(&without, end, last)));
                }
            }
            for (before, after) in [(0, 0), (2, 0), (0, 2), (1, 3)] {
                let search = |dir: &str, max_buffer: usize| {
                    let config = limited(&t.path().join(dir), &[line("needle")], max_buffer);
                    found(Config { before, after, ..config })
                };
                let (left_out, expected) = (search("long", LIMIT), search("empty", MAX_BUFFER));
                assert_eq!(expected.files.len(), 16);
                for file in &expected.files {
                    let mut lines = file.lines.clone();
                    lines.retain(|line| !long.contains(&line.n));
                    assert_eq!(left_out.lines(&file.path), lines, "{} {long:?} {before} {after}", file.path);
                }
                assert_eq!(counts(&left_out), (16, 0, 16, expected.summary.lines));
            }
        }
    }

    #[test]
    fn a_line_that_just_fits_is_searched() {
        // A line counts with its line feed.
        let of = |len: usize| format!("{}needle", "x".repeat(len - 6));
        let t = tree(&[]);
        write(t.path(), "fits", format!("a\n{}\nneedle\n", of(999)));
        write(t.path(), "fits-last", format!("a\n{}", of(1000)));
        write(t.path(), "long", format!("a\n{}\nneedle\n", of(1000)));
        write(t.path(), "long-last", format!("needle\n{}", of(1001)));
        let found = found(limited(t.path(), &[line("needle")], 1000));
        let numbers = |path: &str| found.lines(path).iter().map(|l| l.n).collect::<Vec<_>>();
        assert_eq!((numbers("fits"), numbers("fits-last")), (vec![2, 3], vec![2]));
        assert_eq!((numbers("long"), numbers("long-last")), (vec![3], vec![1]));
        assert_eq!(counts(&found), (4, 0, 2, 5));
    }

    #[test]
    fn a_long_line_is_no_hit_and_no_context_whatever_the_filters() {
        let long = "x".repeat(5000);
        let t = tree(&[("f", &format!("one\n{long}\n\nneedle\n{long}\nsix"))]);
        let numbers = |filters: &[FilterSpec], context: usize| -> Vec<u64> {
            let config = limited(t.path(), filters, 1000);
            let found = found(Config { before: context, after: context, ..config });
            assert_eq!(found.summary.long_lines, 1);
            found.files.iter().flat_map(|f| &f.lines).map(|l| l.n).collect()
        };
        // Patterns that an empty line matches, or that the long line does not have.
        assert_eq!(numbers(&[line_re("^$")], 0), [3]);
        assert_eq!(numbers(&[line_re("y*")], 0), [1, 3, 4, 6]);
        assert_eq!(numbers(&[line_re("y*"), not_line("needle")], 0), [1, 3, 6]);
        assert_eq!(numbers(&[line_re("^$")], 1), [3, 4]);
        assert_eq!(numbers(&[line("needle")], 2), [3, 4, 6]);
        assert!(numbers(&[line("xxx")], 2).is_empty(), "counted without a hit too");
    }

    #[test]
    fn a_nul_byte_in_or_after_a_long_line_makes_the_file_binary() {
        let t = TempDir::new().unwrap();
        let long = "x".repeat(5000);
        write(t.path(), "in.bin", format!("needle\n{long}\0\nneedle\n"));
        write(t.path(), "in-last.bin", format!("needle\n{long}\0{long}"));
        write(t.path(), "after.bin", format!("needle\n{long}\nneedle\nx\0\nneedle\n"));
        write(t.path(), "text.txt", format!("needle\n{long}\n"));
        for context in [0, 2] {
            let config = limited(t.path(), &[line("needle")], 1000);
            let found = found(Config { before: context, after: context, ..config });
            assert_eq!(found.paths(), ["text.txt"]);
            assert_eq!(counts(&found), (4, 0, 1, 1), "a binary file is not one with a line left out");
        }
    }

    #[test]
    fn a_file_with_a_long_line_has_nothing_to_replace() {
        let t = tree(&[("long", &format!("needle\n{}\nneedle needle\n", "x".repeat(5000))), ("short", "needle\n")]);
        let config = limited(t.path(), &[line("needle")], 1000);
        let found = found(Config { replace: Some("pin".into()), ..config });
        assert!(found.file("long").long_lines);
        assert_eq!(found.lines("long")[1].spans, [(0, 6), (7, 13)], "the matches are shown");
        assert!(found.lines("long").iter().all(|l| l.replacements == Some(Vec::new())));
        assert_eq!(found.lines("short")[0].replacements, Some(vec!["pin".to_string()]));
    }

    #[test]
    fn long_lines_are_not_counted_beyond_the_cap() {
        let t = tree(&[("f", &format!("needle\nneedle\n{}\n\nneedle\n", "needle".repeat(1000)))]);
        let config = limited(t.path(), &[line_re("needle|^$")], 1000);
        let found = found(Config { max_lines: 1, count_up_to: Some(100), ..config });
        assert_eq!((found.summary.lines, found.summary.total), (1, Some(4)));
    }

    #[test]
    fn a_search_cancelled_in_a_file_with_a_long_line_does_not_read_it_to_the_end() {
        /// Cancelled once it was asked `left` times.
        struct CancelLater {
            left: AtomicUsize,
        }
        impl Output for CancelLater {
            fn send(&self, _: Item) -> bool {
                true
            }
            fn is_cancelled(&self) -> bool {
                #[allow(deprecated)]
                self.left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_err()
            }
        }
        let long = "x".repeat(2 << 20);
        let t = tree(&[("f", &format!("needle\n{long}\nneedle\n"))]);
        // Asked at the entries of the directory and the file, then while the file is read again.
        for left in [2, 10, 40] {
            let out = CancelLater { left: AtomicUsize::new(left) };
            assert!(!Search::new(limited(t.path(), &[line("needle")], 1000)).unwrap().run(&out));
        }
        let ended = hook::wait(t.path(), 3, Duration::from_secs(10));
        assert_eq!(ended, vec![hook::Ended::Cancelled(0); 3]);
    }

    #[test]
    fn a_file_that_grows_while_it_is_read_is_searched() {
        /// Appends to `file` when it is asked for the `at`th time: before a read, also between the two.
        struct Grow {
            out: Mock,
            file: PathBuf,
            asked: AtomicUsize,
            at: usize,
        }
        impl Output for Grow {
            fn send(&self, item: Item) -> bool {
                self.out.send(item)
            }
            fn is_cancelled(&self) -> bool {
                if self.asked.fetch_add(1, Ordering::SeqCst) == self.at {
                    let mut file = File::options().append(true).open(&self.file).unwrap();
                    std::io::Write::write_all(&mut file, "x".repeat(5000).as_bytes()).unwrap();
                }
                false
            }
        }
        let long = "x".repeat(5000);
        // The last line is long, or only once the file has grown.
        for text in [format!("needle\n{long}"), format!("needle\n{long}\nshort")] {
            let run = |at: usize| {
                let t = tree(&[("f", &text)]);
                let out = Mock::new(usize::MAX, usize::MAX);
                let out = Grow { out, file: t.path().join("f"), asked: AtomicUsize::new(0), at };
                assert!(Search::new(limited(t.path(), &[line("needle")], 1000)).unwrap().run(&out));
                (Found::from_items(out.out.sent.into_inner().unwrap()), out.asked.into_inner())
            };
            let (_, asked) = run(usize::MAX);
            assert!(asked > 4, "{asked}");
            for at in 0..asked {
                let (found, _) = run(at);
                assert_eq!(counts(&found), (1, 0, 1, 1), "{at} of {asked}");
                assert_eq!(found.texts("f"), [(1, "needle")]);
            }
        }
    }

    #[test]
    fn a_file_whose_context_is_beyond_the_buffer_is_searched_without() {
        let t = tree(&[]);
        // The held context lines take more than the buffer's limit, a single line does not. The first is a match
        // of the primary filter that is not kept.
        let wide = "x".repeat(10 << 10);
        let filler = format!("{wide}\n").repeat(60);
        for n in 0..2 * threads() {
            write(t.path(), &format!("a/wide{n}.txt"), format!("{filler}needle no\nneedle yes\n{filler}needle yes\n"));
            write(t.path(), &format!("b/{n}.txt"), "before\nneedle yes\nafter\n");
        }
        // Of a long line only, and of both.
        let long = "x".repeat(300 << 10);
        write(t.path(), "c/long.txt", format!("before\nneedle yes\n{long}\nafter\n"));
        write(t.path(), "d/both.txt", format!("{filler}needle no\nneedle yes\n{long}\n{filler}needle yes\n"));
        let config = limited(t.path(), &[line("needle"), line("yes")], 256 << 10);
        let found = found(Config { before: 50, after: 50, ..config });
        assert_eq!(counts(&found), (4 * threads() + 2, 0, 2, 6 * threads() + 3));
        for file in &found.files {
            let expected = match &file.path[..2] {
                "a/" => "62: 123:",
                "b/" => "1- 2: 3-",
                "c/" => "1- 2: 4-",
                _ => "62: 124:",
            };
            assert_eq!(found.marks(&file.path), expected, "{}", file.path);
        }
    }

    #[test]
    fn a_line_of_malformed_utf_16_is_inexact() {
        let utf16 = |text: &[u16], unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xfeff).chain(text.iter().copied()).flat_map(unit).collect()
        };
        // A surrogate without its other half, in a kept line and in a context line.
        let mut text: Vec<u16> = "needle \u{1f600}\nneedle ".encode_utf16().collect();
        text.push(0xd800);
        text.extend("\nplain ".encode_utf16());
        text.push(0xdc00);
        text.extend("\nplain\n".encode_utf16());
        let t = tree(&[("utf8.txt", "needle \u{fffd}\n")]);
        write(t.path(), "le.txt", utf16(&text, u16::to_le_bytes));
        write(t.path(), "be.txt", utf16(&text, u16::to_be_bytes));
        let mut q = Query::new(t.path(), vec![line("needle")]);
        (q.after, q.replace) = (2, Some("pin".into()));
        let found = run(q);
        for path in ["le.txt", "be.txt"] {
            let lines = found.lines(path);
            assert_eq!(found.texts(path)[1..3], [(2, "needle \u{fffd}"), (3, "plain \u{fffd}")]);
            assert_eq!(lines.iter().map(|l| l.inexact).collect::<Vec<_>>(), [false, true, true, false], "{path}");
            assert_eq!(lines[0].replacements, Some(vec!["pin".to_string()]));
            assert_eq!(lines[1].replacements, None);
        }
        // In UTF-8 the character is one like any other.
        assert!(!found.lines("utf8.txt")[0].inexact);
        assert!(found.lines("utf8.txt")[0].replacements.is_some());
    }

    #[test]
    fn a_search_cancelled_while_it_counts_sends_no_summary() {
        let t = many(2000, 1);
        let out = CancelAfterFirstItem::default();
        let config = Config {
            dir: t.path().to_path_buf(),
            filters: Filters::compile(&[line("needle")], Case::Smart).unwrap(),
            types: None,
            globs: None,
            ignore_files: IgnoreFiles::All,
            include_hidden: true,
            ignores: Vec::new(),
            // The first item fills the cap, so the search counts when it is cancelled.
            max_lines: 1,
            max_columns: 500,
            before: 0,
            after: 0,
            sort_budget: Duration::ZERO,
            started: Instant::now(),
            replace: None,
            count_up_to: Some(100_000),
            max_buffer: MAX_BUFFER,
        };
        assert!(!Search::new(config).unwrap().run(&out));
        let sent = out.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(matches!(sent[0], Item::File { .. }));
        let ended = hook::wait(t.path(), 1, Duration::from_secs(10));
        let [hook::Ended::Cancelled(searched)] = ended[..] else { panic!("{ended:?}") };
        assert!(searched < 2000, "the walk stops: {searched}");
        // Each thread quits at its next entry, and the search asks once more at the end.
        assert!(out.asked_after.load(Ordering::SeqCst) <= threads() + 1, "{:?}", out.asked_after);
    }

    #[test]
    fn a_quick_search_is_sorted_by_path() {
        // Byte order: uppercase before lowercase, `-` and `.` before `/`, non-ASCII last.
        let names = ["b/a", "a/z", "a/b/c", "a-b", "a.b", "B", "a", "ä", "z", "a/b0", "ab"];
        let t = TempDir::new().unwrap();
        for name in names {
            write(t.path(), &format!("{name}.txt"), "needle\n");
        }
        for i in 0..300 {
            write(t.path(), &format!("many/f{i:03}"), "needle\n");
        }
        let found = find(t.path(), "needle");
        assert!(found.summary.sorted);
        assert_eq!(found.paths().len(), names.len() + 300);
        assert_eq!(found.paths(), found.sorted_paths());
        let first: Vec<&str> = found.paths().into_iter().filter(|p| !p.starts_with("many/")).collect();
        assert_eq!(
            first,
            [
                "B.txt",
                "a-b.txt",
                "a.b.txt",
                "a.txt",
                "a/b/c.txt",
                "a/b0.txt",
                "a/z.txt",
                "ab.txt",
                "b/a.txt",
                "z.txt",
                "ä.txt"
            ]
        );
    }

    #[test]
    fn without_a_sort_budget_everything_is_streamed_as_found() {
        let t = many(400, 1);
        let mut q = Query::new(t.path(), vec![line("needle")]);
        q.sort_budget_ms = 0;
        let found = run(q);
        assert!(!found.summary.sorted);
        assert_eq!(found.files.len(), 400);
        assert_eq!(found.sorted_paths().len(), 400);
        assert_eq!((found.summary.files_matched, found.summary.lines, found.summary.truncated), (400, 400, false));

        // Also when nothing is found.
        let mut q = Query::new(t.path(), vec![line("absent")]);
        q.sort_budget_ms = 0;
        assert!(!run(q).summary.sorted);
    }

    /// A file of `total` lines: `needle N` on the lines in `hits`, `line N` on the others.
    fn numbered(total: u64, hits: &[u64]) -> String {
        (1..=total).map(|n| format!("{} {n}\n", if hits.contains(&n) { "needle" } else { "line" })).collect()
    }

    /// Searches `dir` for `needle` with context lines.
    fn around(dir: &Path, before: usize, after: usize) -> Found {
        let mut q = Query::new(dir, vec![line("needle")]);
        (q.before, q.after) = (before, after);
        run(q)
    }

    #[test]
    fn context_lines_before_after_and_both() {
        let t = tree(&[("a", &numbered(9, &[5]))]);
        assert_eq!(around(t.path(), 2, 0).marks("a"), "3- 4- 5:");
        assert_eq!(around(t.path(), 0, 2).marks("a"), "5: 6- 7-");
        let found = around(t.path(), 1, 3);
        assert_eq!(found.marks("a"), "4- 5: 6- 7- 8-");
        assert_eq!(found.texts("a"), [(4, "line 4"), (5, "needle 5"), (6, "line 6"), (7, "line 7"), (8, "line 8")]);
        let lines = found.lines("a");
        assert_eq!(lines[1].spans, [(0, 6)]);
        for l in lines.iter().filter(|l| l.context) {
            assert!(l.spans.is_empty() && l.secondary.is_empty() && !l.inexact, "{l:?}");
        }
        // Context lines are not counted.
        let s = found.summary;
        assert_eq!((s.files_matched, s.lines, s.truncated), (1, 1, false));
    }

    #[test]
    fn context_ends_at_the_start_and_the_end_of_a_file() {
        let t = tree(&[("start", "needle\nx\n"), ("end", "x\ny\nneedle"), ("alone", "needle\n")]);
        let found = around(t.path(), 3, 3);
        assert_eq!(found.marks("start"), "1: 2-");
        assert_eq!(found.marks("end"), "1- 2- 3:");
        assert_eq!(found.marks("alone"), "1:");
        assert_eq!(found.texts("end"), [(1, "x"), (2, "y"), (3, "needle")]);
    }

    #[test]
    fn overlapping_and_touching_context_gives_each_line_once() {
        let t = tree(&[("a", &numbered(12, &[3, 6])), ("b", &numbered(12, &[3, 4, 9]))]);
        // Lines 4 and 5 are after the first hit and before the second.
        let found = around(t.path(), 2, 2);
        assert_eq!(found.marks("a"), "1- 2- 3: 4- 5- 6: 7- 8-");
        // A kept line within reach of another one stays a kept line.
        assert_eq!(found.marks("b"), "1- 2- 3: 4: 5- 6- 7- 8- 9: 10- 11-");
        // The two groups touch.
        let found = around(t.path(), 1, 1);
        assert_eq!(found.marks("a"), "2- 3: 4- 5- 6: 7-");
        assert_eq!(found.marks("b"), "2- 3: 4: 5- 8- 9: 10-");
        // More context than there are lines between the hits and around them.
        let found = around(t.path(), 50, 50);
        for file in ["a", "b"] {
            let numbers: Vec<u64> = found.lines(file).iter().map(|l| l.n).collect();
            assert_eq!(numbers, (1..=12).collect::<Vec<_>>(), "{file}");
        }
        assert_eq!(found.summary.lines, 5);
    }

    #[test]
    fn groups_apart_leave_a_jump_in_the_line_numbers() {
        let t = tree(&[("a", &numbered(20, &[2, 9, 15]))]);
        assert_eq!(around(t.path(), 1, 1).marks("a"), "1- 2: 3- 8- 9: 10- 14- 15: 16-");
        assert_eq!(around(t.path(), 2, 0).marks("a"), "1- 2: 7- 8- 9: 13- 14- 15:");
        assert_eq!(around(t.path(), 0, 2).marks("a"), "2: 3- 4- 9: 10- 11- 15: 16- 17-");
    }

    #[test]
    fn a_dropped_match_is_context_and_has_none_of_its_own() {
        let content = "one\nneedle skip\nneedle keep\nfour\nfive\nsix\nseven\nneedle skip\nnine\nten\n";
        let t = tree(&[("a", content)]);
        let search = |before: usize, after: usize| {
            let mut q = Query::new(t.path(), vec![line("needle"), not_line("skip")]);
            (q.before, q.after) = (before, after);
            run(q)
        };
        let found = search(1, 1);
        assert_eq!(found.marks("a"), "2- 3: 4-", "nothing around line 8");
        let dropped = &found.lines("a")[0];
        assert_eq!((dropped.text.as_str(), dropped.spans.is_empty()), ("needle skip", true));
        assert_eq!(found.summary.lines, 1);
        // After a kept line as well, and at the far end of the reach.
        assert_eq!(search(0, 5).marks("a"), "3: 4- 5- 6- 7- 8-");
        assert_eq!(search(0, 4).marks("a"), "3: 4- 5- 6- 7-");
        // The searcher's context of a dropped match is counted from the kept line, not from that match.
        let t = tree(&[("a", "one\ntwo\nneedle skip\nfour\nfive\nneedle keep\nseven\nneedle skip\nnine\nten\n")]);
        let search = |before: usize, after: usize| {
            let mut q = Query::new(t.path(), vec![line("needle"), not_line("skip")]);
            (q.before, q.after) = (before, after);
            run(q)
        };
        assert_eq!(search(2, 1).marks("a"), "4- 5- 6: 7-");
        assert_eq!(search(3, 2).marks("a"), "3- 4- 5- 6: 7- 8-");
        assert_eq!(search(4, 3).marks("a"), "2- 3- 4- 5- 6: 7- 8- 9-");
    }

    #[test]
    fn a_file_whose_matches_are_all_dropped_gives_no_item_with_context() {
        let t = tree(&[("dropped", "one\nneedle skip\nthree\nneedle skip\n"), ("kept", "one\nneedle\nthree\n")]);
        let mut q = Query::new(t.path(), vec![line("needle"), not_line("skip")]);
        (q.before, q.after) = (2, 2);
        let found = run(q);
        assert_eq!(found.paths(), ["kept"]);
        let s = found.summary;
        assert_eq!((s.files_searched, s.files_matched, s.lines), (2, 1, 1));
    }

    #[test]
    fn context_lines_do_not_count_for_the_cap() {
        let t = tree(&[("a", &numbered(14, &[2, 5, 8, 11]))]);
        let search = |max_lines: usize| {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            (q.before, q.after, q.max_lines) = (1, 1, max_lines);
            run(q)
        };
        let found = search(5);
        assert_eq!(found.marks("a"), "1- 2: 3- 4- 5: 6- 7- 8: 9- 10- 11: 12-");
        assert_eq!((found.summary.lines, found.summary.truncated), (4, false));
        // The search stops at the kept line that fills the cap: it has its line before, not its line after.
        let found = search(2);
        assert_eq!(found.marks("a"), "1- 2: 3- 4- 5:");
        assert_eq!((found.summary.lines, found.summary.truncated), (2, true));
        let found = search(1);
        assert_eq!(found.marks("a"), "1- 2:");
        assert_eq!((found.summary.lines, found.summary.truncated), (1, true));
        let found = search(4);
        assert_eq!(found.marks("a"), "1- 2: 3- 4- 5: 6- 7- 8: 9- 10- 11:");
        assert_eq!((found.summary.lines, found.summary.truncated), (4, true));
        let found = search(0);
        assert!(found.files.is_empty());
        assert_eq!((found.summary.lines, found.summary.truncated), (0, true));
    }

    #[test]
    fn the_line_cap_is_exact_with_many_files_and_context() {
        let t = TempDir::new().unwrap();
        for d in 0..16 {
            std::fs::create_dir(t.path().join(format!("d{d:02}"))).unwrap();
        }
        let hits = [3, 4, 9];
        let content = numbered(12, &hits);
        for i in 0..2000 {
            std::fs::write(t.path().join(format!("d{:02}/f{i:04}", i % 16)), &content).unwrap();
        }
        let (before, after) = (2, 1);
        for (max_lines, sort_budget_ms) in [(50, 0), (50, 60_000), (1, 0), (500, 0), (1000, 60_000)] {
            let mut q = Query::new(t.path(), vec![line("needle")]);
            (q.before, q.after, q.max_lines, q.sort_budget_ms) = (before, after, max_lines, sort_budget_ms);
            let found = run(q);
            let what = format!("max-lines {max_lines}, budget {sort_budget_ms}: {:?}", found.summary);
            assert_eq!(found.total_kept(), max_lines, "{what}");
            assert_eq!(found.summary.lines, max_lines, "{what}");
            assert!(found.total_lines() > max_lines, "{what}");
            assert!(found.summary.truncated, "{what}");
            assert_eq!(found.summary.files_matched, found.files.len(), "{what}");
            assert!(found.summary.files_searched < 2000, "the walk stops: {what}");
            for file in &found.files {
                let marks = found.marks(&file.path);
                let kept: Vec<u64> = file.lines.iter().filter(|l| !l.context).map(|l| l.n).collect();
                // A file that does not fit as a whole gives its first kept lines.
                assert!(!kept.is_empty() && kept[..] == hits[..kept.len()], "{marks}: {what}");
                assert!(file.lines.windows(2).all(|pair| pair[0].n < pair[1].n), "{marks}: {what}");
                // Every kept line has its lines before, and no context line is out of reach of a kept line.
                for k in &kept {
                    assert!((k - 2..*k).all(|n| file.lines.iter().any(|l| l.n == n)), "{marks}: {what}");
                }
                for l in file.lines.iter().filter(|l| l.context) {
                    let near = |k: &u64| (l.n < *k && k - l.n <= 2) || (l.n > *k && l.n - k <= 1);
                    assert!(kept.iter().any(near), "line {} of {marks}: {what}", l.n);
                }
            }
        }
    }

    #[test]
    fn lines_are_cut_after_the_last_kept_line_that_fits() {
        let line = |n: u64, context: bool| Line {
            n,
            text: String::new(),
            spans: Vec::new(),
            secondary: Vec::new(),
            inexact: false,
            context,
            replacements: None,
        };
        // "1- 2: 3- 4- 5: 6: 7- 9- 10:"
        let all: Vec<Line> = [(1, true), (2, false), (3, true), (4, true), (5, false), (6, false), (7, true)]
            .into_iter()
            .chain([(9, true), (10, false)])
            .map(|(n, context)| line(n, context))
            .collect();
        let cut = |count: usize| {
            let mut lines = all.clone();
            truncate_kept(&mut lines, count);
            lines.iter().map(|l| l.n).collect::<Vec<_>>()
        };
        assert_eq!(cut(0), [0u64; 0]);
        assert_eq!(cut(1), [1, 2]);
        assert_eq!(cut(2), [1, 2, 3, 4, 5]);
        assert_eq!(cut(3), [1, 2, 3, 4, 5, 6]);
        assert_eq!(cut(4), [1, 2, 3, 4, 5, 6, 7, 9, 10]);
        assert_eq!(cut(5).len(), all.len(), "more than there are");
    }

    #[test]
    fn a_cut_context_line_is_inexact() {
        let t = TempDir::new().unwrap();
        write(t.path(), "a", "a long line before\nneedle\nshort\nbad \u{e4}".as_bytes());
        write(t.path(), "b", b"needle\ncaf\xff\n");
        let mut q = Query::new(t.path(), vec![line("needle")]);
        (q.before, q.after, q.max_columns) = (1, 2, 6);
        let found = run(q);
        let lines = found.lines("a");
        assert_eq!(found.marks("a"), "1- 2: 3- 4-");
        assert_eq!((lines[0].text.as_str(), lines[0].inexact), ("a long", true));
        assert_eq!((lines[1].text.as_str(), lines[1].inexact), ("needle", false));
        assert_eq!((lines[2].text.as_str(), lines[2].inexact), ("short", false));
        assert_eq!((lines[3].text.as_str(), lines[3].inexact), ("bad \u{e4}", false), "characters, not bytes");
        // Invalid UTF-8 in a context line, as in a kept line.
        let l = &found.lines("b")[1];
        assert_eq!((l.text.as_str(), l.inexact, l.context), ("caf\u{fffd}", true, true));
    }

    #[test]
    fn crlf_context_lines_come_without_carriage_return() {
        let t = tree(&[("a", "first\r\nneedle\r\nthird\r\nlast\r")]);
        let found = around(t.path(), 1, 2);
        assert_eq!(found.marks("a"), "1- 2: 3- 4-");
        assert_eq!(found.texts("a"), [(1, "first"), (2, "needle"), (3, "third"), (4, "last\r")]);
        assert!(found.lines("a").iter().all(|l| !l.inexact));
    }

    #[test]
    fn binary_files_are_skipped_with_context() {
        let t = TempDir::new().unwrap();
        write(t.path(), "text.txt", "one\nneedle\nthree\n");
        // The NUL byte in a line before, in a line after, and far from every match.
        write(t.path(), "before.bin", b"one\0\nneedle\nthree\n");
        write(t.path(), "after.bin", b"one\nneedle\nthree\0\n");
        write(t.path(), "far.bin", b"one\nneedle\nthree\nfour\nfive\nsix\0\n");
        let found = around(t.path(), 1, 1);
        assert_eq!(found.paths(), ["text.txt"]);
        assert_eq!(found.marks("text.txt"), "1- 2: 3-");
        let s = found.summary;
        assert_eq!((s.files_searched, s.files_matched, s.lines, s.skipped), (4, 1, 1, 0));
    }

    #[test]
    fn a_binary_file_gives_nothing_when_its_nul_byte_comes_after_collected_lines() {
        let t = TempDir::new().unwrap();
        // The NUL byte lies beyond the searcher's first buffer, so a hit and its context are collected before.
        let mut late = b"one\nneedle\nthree\n".to_vec();
        late.extend(std::iter::repeat_n(&b"filler line\n"[..], 30_000).flatten());
        late.extend_from_slice(b"nul\0\n");
        write(t.path(), "late.bin", &late);
        for (before, after) in [(0, 0), (1, 1), (0, 3), (3, 0)] {
            let found = around(t.path(), before, after);
            assert!(found.paths().is_empty(), "{before}/{after}: {:?}", found.paths());
            assert_eq!((found.summary.files_searched, found.summary.lines), (1, 0), "{before}/{after}");
        }
    }

    #[test]
    fn without_context_the_items_are_those_of_a_search_without_the_fields() {
        let t = tree(&[("a", "one\nneedle skip\nneedle keep\nfour\nneedle two\n"), ("b", "x\nneedle\nx\n")]);
        let query = || Query::new(t.path(), vec![line("needle"), not_line("skip")]);
        // `Query::new` has the request's defaults.
        assert_eq!((query().before, query().after), (0, 0));
        let found = run(query());
        let kept = |n: u64, text: &str| Line {
            n,
            text: text.to_string(),
            spans: vec![(0, 6)],
            secondary: Vec::new(),
            inexact: false,
            context: false,
            replacements: None,
        };
        assert_eq!(found.paths(), ["a", "b"]);
        assert_eq!(found.lines("a"), [kept(3, "needle keep"), kept(5, "needle two")]);
        assert_eq!(found.lines("b"), [kept(2, "needle")]);
        assert_eq!((found.summary.lines, found.total_lines()), (3, 3));
        // One side on adds context lines to the same kept lines.
        let mut q = query();
        q.after = 1;
        let with = run(q);
        assert_eq!(with.marks("a"), "3: 4- 5:");
        for file in ["a", "b"] {
            let kept: Vec<&Line> = with.lines(file).iter().filter(|l| !l.context).collect();
            assert_eq!(kept, found.lines(file).iter().collect::<Vec<_>>(), "{file}");
        }
        assert_ne!(with.files, found.files);
    }

    #[test]
    fn context_in_a_file_larger_than_the_searchers_buffer() {
        // About 130 KiB, twice the buffer; hits near the start, in the middle and near the end.
        let hits = [3, 6_500, 12_998];
        let content = numbered(13_000, &hits);
        assert!(content.len() > 2 * 64 * 1024, "{}", content.len());
        let t = tree(&[("a", &content)]);
        let found = around(t.path(), 2, 3);
        assert_eq!(
            found.marks("a"),
            "1- 2- 3: 4- 5- 6- 6498- 6499- 6500: 6501- 6502- 6503- 12996- 12997- 12998: 12999- 13000-"
        );
        let text = |n: u64| found.lines("a").iter().find(|l| l.n == n).unwrap().text.clone();
        assert_eq!(
            (text(3).as_str(), text(6_499).as_str(), text(13_000).as_str()),
            ("needle 3", "line 6499", "line 13000")
        );
        assert_eq!(found.summary.lines, 3);
        // A hit on each side of the buffer boundary, with more context than lines between them.
        let t = tree(&[("b", &numbered(13_000, &[6_553, 6_554]))]);
        let found = around(t.path(), 1, 1);
        assert_eq!(found.marks("b"), "6552- 6553: 6554: 6555-");
    }

    #[test]
    fn the_cap_with_a_dropped_match_in_the_same_file() {
        let content = "one\nneedle skip\nthree\nneedle a\nfive\nneedle skip\nneedle b\nneedle c\nnine\n";
        let t = tree(&[("a", content)]);
        let search = |max_lines: usize| {
            let mut q = Query::new(t.path(), vec![line("needle"), not_line("skip")]);
            (q.before, q.after, q.max_lines) = (2, 2, max_lines);
            run(q)
        };
        // The dropped match 2 is context of the kept line 4; 5 and 6 are context of 4 and before 7.
        let found = search(3);
        assert_eq!(found.marks("a"), "2- 3- 4: 5- 6- 7: 8:");
        assert_eq!((found.total_kept(), found.summary.lines, found.summary.truncated), (3, 3, true));
        assert_eq!(found.lines("a")[0].text, "needle skip");
        // Cut at the kept line 7: its lines before, none after, the dropped match 6 among the lines before.
        let found = search(2);
        assert_eq!(found.marks("a"), "2- 3- 4: 5- 6- 7:");
        assert_eq!((found.total_kept(), found.summary.lines, found.summary.truncated), (2, 2, true));
        // Cut at the first kept line: the dropped match before it is context, nothing after.
        let found = search(1);
        assert_eq!(found.marks("a"), "2- 3- 4:");
        assert_eq!((found.total_kept(), found.summary.lines, found.summary.truncated), (1, 1, true));
        // No cut.
        let found = search(4);
        assert_eq!(found.marks("a"), "2- 3- 4: 5- 6- 7: 8: 9-");
        assert_eq!((found.summary.lines, found.summary.truncated), (3, false));
    }

    #[test]
    fn a_last_line_without_terminator_as_hit_or_context() {
        let t = tree(&[("hit", "one\ntwo\nneedle"), ("ctx", "needle\ntwo\nlast"), ("both", "needle\nneedle")]);
        let found = around(t.path(), 1, 1);
        assert_eq!(found.marks("hit"), "2- 3:");
        assert_eq!(found.texts("hit"), [(2, "two"), (3, "needle")]);
        assert_eq!(found.lines("hit")[1].spans, [(0, 6)]);
        assert_eq!(found.marks("ctx"), "1: 2-");
        let found = around(t.path(), 0, 2);
        assert_eq!(found.marks("ctx"), "1: 2- 3-");
        assert_eq!(found.texts("ctx")[2], (3, "last"));
        assert!(found.lines("ctx").iter().all(|l| !l.inexact));
        assert_eq!(found.marks("both"), "1: 2:");
        // Combined with a cap.
        let capped = |dir: &Path, max_lines: usize| {
            let mut q = Query::new(dir, vec![line("needle")]);
            (q.before, q.after, q.max_lines) = (1, 2, max_lines);
            run(q)
        };
        let t = tree(&[("hit", "one\nneedle\nneedle")]);
        let found = capped(t.path(), 2);
        assert_eq!(found.marks("hit"), "1- 2: 3:");
        assert_eq!(found.lines("hit")[2].text, "needle");
        let found = capped(t.path(), 1);
        assert_eq!((found.marks("hit"), found.summary.truncated), ("1- 2:".to_string(), true));
        let t = tree(&[("ctx", "needle\ntwo\nlast")]);
        // The cap is not reached, so the unterminated context line at the end of the file arrives.
        let found = capped(t.path(), 2);
        assert_eq!(found.marks("ctx"), "1: 2- 3-");
        assert_eq!(found.texts("ctx")[2], (3, "last"));
        // The cap is reached at the hit: no context after it.
        assert_eq!(capped(t.path(), 1).marks("ctx"), "1:");
        // The cut falls on the first hit of `hit`, whose last line is never reached.
        let t = tree(&[("hit", "one\nneedle\nlast\nneedle")]);
        assert_eq!(capped(t.path(), 1).marks("hit"), "1- 2:");
        assert_eq!(capped(t.path(), 2).marks("hit"), "1- 2: 3- 4:");
    }
}
