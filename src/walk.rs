//! The file walker: lists the indexed files below a project root.
//!
//! Rules (spec "What is indexed"):
//! - Regular files and symbolic links to files are entries. Directories are not. Symbolic links are never
//!   followed: a symlink to a directory is not descended into and is not listed (directories are not entries); a
//!   dangling symlink (or any symlink whose target cannot be stat'ed) is not a link to a file and is skipped
//!   silently, not counted.
//! - `.gitignore`, `.ignore`, `.git/info/exclude` and the global git excludes apply, also outside a git repository
//!   ([`IgnoreRules`]). The deepest directory with a matching line decides; `.ignore` files go before `.gitignore`
//!   files, those before `info/exclude`, that before the global excludes.
//! - Ignore files are read from the top level of the git repository downwards, as git does: for a root in a
//!   repository not those above its top level, and for a repository inside the tree not those outside it. Without
//!   a repository those of every directory above the root apply. A `.git` that is no repository (no `HEAD`) is no
//!   boundary.
//! - In a linked worktree or a submodule `.git` is a file that names the git directory; the `info/exclude` found
//!   there applies.
//! - Hidden files are included unless `include_hidden` is false; then an ignore file cannot bring one back
//!   (`!.github`).
//! - Directories named `.git`, `.hg`, `.svn`, `.jj` are never walked, at any depth. A plain *file* with such a
//!   name (e.g. the `.git` pointer file of a worktree) is a normal file.
//! - `ignores` are extra gitignore-syntax lines relative to the root. They are compiled into one
//!   `ignore::gitignore::Gitignore` rooted at the root and applied in `filter_entry`. They act as an additional
//!   exclusion layer: an ignored path stays ignored, and a `!negation` in `ignores` only cancels other extra
//!   lines, it cannot re-include a path hidden by a `.gitignore`.
//! - Paths are reported relative to the root with `/` as separator and no leading `./`.
//! - File names that are not valid UTF-8 and walk errors (e.g. unreadable directories) are skipped and counted
//!   in [`WalkStats::skipped`].

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{WalkBuilder, WalkState};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

/// Version control directories that are never walked.
pub const VCS_DIRS: [&str; 4] = [".git", ".hg", ".svn", ".jj"];

/// Maximum number of paths per batch passed to the callback.
pub const BATCH_SIZE: usize = 1000;

/// Called with the root-relative path of a directory or symbolic link (see [`Visitor`]).
pub type OnPath = Arc<dyn Fn(&str) + Send + Sync>;

/// Told about what a walk meets, from several threads (see [`walk_dirs`]).
pub struct Visitor {
    /// Every directory below the start directory that the walk descends into, before its contents are listed.
    pub on_dir: OnPath,
    /// Every symbolic link that is not excluded, before its target is looked at.
    pub on_link: OnPath,
    /// See [`OnGit`].
    pub on_git: OnGit,
    /// See [`IgnoreRules::recalling`].
    pub recall: Option<Recall>,
}

/// Called with the root-relative path of a directory with a `.git`, and with what was found of it, when the rules of the
/// directory are about to be read. A repository that is being created, copied or unpacked can get the rest later. The
/// last argument is there when `.git` is a file.
pub type OnGit = Arc<dyn Fn(&str, GitState, Option<GitFile>) + Send + Sync>;

/// Returns what the `.git` file of a directory (root-relative) led to when somebody met it before.
pub type Recall = Arc<dyn Fn(&str) -> Option<GitFile> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct WalkConfig {
    /// Absolute path of the project root.
    pub root: PathBuf,
    pub include_hidden: bool,
    /// Extra gitignore-syntax lines relative to the root.
    pub ignores: Vec<String>,
    /// Extra `ignores` and the VCS directory rule apply in any case.
    pub ignore_files: IgnoreFiles,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkStats {
    /// Paths sent to the callback.
    pub files: usize,
    /// Non-UTF-8 names and walk errors.
    pub skipped: usize,
    pub millis: u64,
    /// The cancellation predicate fired; the listing is incomplete.
    pub cancelled: bool,
}

fn build_extra(config: &WalkConfig) -> Result<Gitignore, String> {
    build_extra_lines(&config.root, &config.ignores)
}

fn build_extra_lines(root: &Path, ignores: &[String]) -> Result<Gitignore, String> {
    let mut b = GitignoreBuilder::new(root);
    for line in ignores {
        b.add_line(None, line).map_err(|e| format!("invalid ignore pattern {line:?}: {e}"))?;
    }
    b.build().map_err(|e| e.to_string())
}

/// Checks that the extra `ignores` of `config` are valid gitignore lines (the error [`walk`] would report).
pub fn check_ignores(config: &WalkConfig) -> Result<(), String> {
    build_extra(config).map(|_| ())
}

/// Root-relative, `/`-separated form of `path`; `None` if it is not below `root` or not valid UTF-8.
pub(crate) fn rel_string(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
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

fn first_line(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().next().map(str::to_string)
}

/// How far a `.git` is complete, as far as the ignore rules depend on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitState {
    /// It is a repository (it has a `HEAD`), so its directory is a top level.
    repository: bool,
    /// The directory `info` for the `info/exclude` is there.
    info: bool,
}

impl GitState {
    pub fn is_complete(self) -> bool {
        self.repository && self.info
    }
}

/// The state of `<dir>/.git`; `None` without one.
pub fn git_state(dir: &Path) -> Option<GitState> {
    git_entry(dir).state
}

/// What the `.git` file of a linked worktree or a submodule leads to, which can be on another disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitFile {
    state: GitState,
    /// The directory for the `info/exclude` that applies, if the file names a git directory. It need not exist.
    info: Option<PathBuf>,
    /// What was in that `info/exclude`, `None` without one. The rules are made of this.
    exclude: Option<Vec<u8>>,
}

impl GitFile {
    /// The directory for the `info/exclude`, if it was there.
    pub fn info(&self) -> Option<&Path> {
        self.info.as_deref().filter(|_| self.state.info)
    }

    /// The directory for the `info/exclude` is not there any more.
    pub fn lose_info(&mut self) {
        self.state.info = false;
    }

    /// Whether another `info/exclude` is there now than the rules are made of.
    pub fn is_outdated(&self) -> bool {
        self.info().is_some_and(|info| read_rules(&info.join("exclude")) != self.exclude)
    }
}

/// What `<dir>/.git` tells about `dir`.
#[derive(Default)]
struct GitEntry {
    /// `None` without a `.git`.
    state: Option<GitState>,
    /// The `info/exclude` of a `.git` directory (it need not exist).
    exclude: Option<PathBuf>,
    /// There if `.git` is a file.
    file: Option<GitFile>,
}

fn git_entry(dir: &Path) -> GitEntry {
    let entry = dir.join(".git");
    let Ok(meta) = std::fs::metadata(&entry) else { return GitEntry::default() };
    if !meta.is_dir() {
        return git_file(dir, &entry).into();
    }
    let (state, info) = git_dir_state(&entry);
    GitEntry { state: Some(state), exclude: Some(info.join("exclude")), file: None }
}

/// The state of a git directory, and the directory for the `info/exclude` that applies.
fn git_dir_state(git_dir: &Path) -> (GitState, PathBuf) {
    // A linked worktree shares the `info/exclude` of the main repository.
    let common =
        first_line(&git_dir.join("commondir")).map_or_else(|| git_dir.to_path_buf(), |line| git_dir.join(line));
    let info = common.join("info");
    let state = GitState { repository: git_dir.join("HEAD").symlink_metadata().is_ok(), info: info.is_dir() };
    (state, info)
}

/// Follows the `.git` file `entry` of `dir`, of a linked worktree or a submodule.
fn git_file(dir: &Path, entry: &Path) -> GitFile {
    let line = first_line(entry);
    let Some(target) = line.as_deref().and_then(|line| line.strip_prefix("gitdir:")) else {
        return GitFile::default();
    };
    #[cfg(test)]
    crate::watch::hook::at(dir, crate::watch::hook::Point::GitFile);
    // The path may be relative.
    let (state, info) = git_dir_state(&dir.join(target.trim_start()));
    let exclude = read_rules(&info.join("exclude"));
    GitFile { state, info: Some(info), exclude }
}

impl From<GitFile> for GitEntry {
    fn from(file: GitFile) -> Self {
        GitEntry { state: Some(file.state), exclude: None, file: Some(file) }
    }
}

impl GitEntry {
    /// The directory is the top level of a repository, a linked worktree or a submodule.
    fn top_level(&self) -> bool {
        self.state.is_some_and(|state| state.repository)
    }
}

/// The rules both kinds of walk share.
struct Rules {
    root: PathBuf,
    include_hidden: bool,
    ignore_files: IgnoreFiles,
    extra: Gitignore,
    types: Option<ignore::types::Types>,
    /// Consulted for entries that passed every other rule (not for the walk's start directory).
    filter: Option<EntryFilter>,
    on_dir: Option<OnPath>,
    on_git: Option<OnGit>,
    recall: Option<Recall>,
}

/// The configured walk builder: the one implementation of the rules (the index's parallel walk, the test
/// reference walk and [`walker`]).
fn make_builder_from(rules: Rules, start: &Path) -> WalkBuilder {
    let Rules { root, include_hidden, ignore_files, extra, types, filter, on_dir, on_git, recall } = rules;
    let mut b = WalkBuilder::new(start);
    b.hidden(!include_hidden)
        // The `ignore` crate reads ignore files above a repository too; see [`IgnoreRules`].
        .parents(false)
        .ignore(false)
        .git_ignore(false)
        .git_exclude(false)
        .git_global(false)
        .follow_links(false)
        .threads(std::thread::available_parallelism().map_or(1, |n| n.get()));
    if let Some(types) = types {
        b.types(types);
    }
    let ignore_rules =
        IgnoreRules::with_extra(root.clone(), include_hidden, extra, ignore_files).telling(on_git).recalling(recall);
    // `filter_entry` runs after the `ignore` crate's own rules (hidden, types) and before a
    // directory's contents are read, so `on_dir` sees exactly the directories the walk descends into, before it
    // lists them.
    b.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        // The hidden rule is among these too: the `ignore` crate does not treat an entry as hidden when a selected
        // file type whitelists it.
        if ignore_rules.excludes(entry.path(), is_dir) {
            return false;
        }
        // The relative path is built only when somebody asks for it: the index's walk needs it for
        // directories alone.
        let on_dir = if is_dir { on_dir.as_ref() } else { None };
        if filter.is_some() || on_dir.is_some() {
            let rel = rel_string(&root, entry.path());
            if let (Some(filter), Some(rel)) = (&filter, &rel)
                && !filter(rel, is_dir)
            {
                return false;
            }
            if let (Some(on_dir), Some(rel)) = (on_dir, &rel) {
                on_dir(rel);
            }
        }
        true
    });
    b
}

/// The index's walk builder (shared by the parallel walk and the test reference walk).
fn make_builder(
    config: &WalkConfig,
    start: &Path,
    extra: Gitignore,
    on_dir: Option<OnPath>,
    on_git: Option<OnGit>,
    recall: Option<Recall>,
) -> WalkBuilder {
    let rules = Rules {
        root: config.root.clone(),
        include_hidden: config.include_hidden,
        ignore_files: config.ignore_files,
        extra,
        types: None,
        filter: None,
        on_dir,
        on_git,
        recall,
    };
    make_builder_from(rules, start)
}

/// Options of a walk for callers other than the index (see [`walker`]).
pub struct WalkOptions {
    /// Absolute directory to walk. Extra `ignores` are relative to it.
    pub root: PathBuf,
    pub include_hidden: bool,
    /// Extra gitignore-syntax lines, as in [`WalkConfig::ignores`].
    pub ignores: Vec<String>,
    /// Extra `ignores` and the VCS directory rule apply in any case.
    pub ignore_files: IgnoreFiles,
    /// Restricts files to these types; `None` means all files. Directories are not affected by types.
    pub types: Option<ignore::types::Types>,
}

/// Decides for an entry whether to keep it: called with the root-relative path (`/`-separated, no leading `./`
/// or `/`) and whether it is a directory. Returning false for a directory means it is not entered.
pub type EntryFilter = Arc<dyn Fn(&str, bool) -> bool + Send + Sync>;

/// A parallel walker over `options.root` with the rules of the index's walk (VCS directories never entered,
/// symbolic links not followed, hidden files per `include_hidden`, extra `ignores` as an additional exclusion
/// layer, ignore files per `ignore_files`) and the walker's thread count.
///
/// With `include_hidden` false no entry whose name starts with a dot is yielded, also not a file that
/// `options.types` selects (the `ignore` crate alone would yield that one).
///
/// `filter`, if given, is consulted for every entry below the root that passed the other rules, not for the root
/// itself. An entry whose path is not valid UTF-8 cannot be given to the filter: it is kept, and the caller
/// decides what to do with it (use [`rel_string`], which returns `None` for it).
///
/// Errors: an invalid `ignores` line (the message of [`check_ignores`]).
pub fn walker(options: &WalkOptions, filter: Option<EntryFilter>) -> Result<ignore::WalkParallel, String> {
    let extra = build_extra_lines(&options.root, &options.ignores)?;
    let rules = Rules {
        root: options.root.clone(),
        include_hidden: options.include_hidden,
        ignore_files: options.ignore_files,
        extra,
        types: options.types.clone(),
        filter,
        on_dir: None,
        on_git: None,
        recall: None,
    };
    Ok(make_builder_from(rules, &options.root).build_parallel())
}

/// Is this walk entry an index entry (regular file or symlink to a file)?
pub(crate) fn is_file_entry(entry: &ignore::DirEntry) -> bool {
    match entry.file_type() {
        Some(t) if t.is_file() => true,
        Some(t) if t.is_symlink() => std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()),
        _ => false,
    }
}

struct Batcher<'a> {
    buf: Vec<String>,
    on_batch: &'a (dyn Fn(Vec<String>) + Sync),
    cancelled: &'a AtomicBool,
}

impl Batcher<'_> {
    fn push(&mut self, path: String) {
        self.buf.push(path);
        if self.buf.len() >= BATCH_SIZE {
            self.flush();
        }
    }
    fn flush(&mut self) {
        if !self.buf.is_empty() && !self.cancelled.load(Ordering::Relaxed) {
            (self.on_batch)(std::mem::take(&mut self.buf));
        }
    }
}

impl Drop for Batcher<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Walk the project and send root-relative paths to `on_batch` in batches of at most [`BATCH_SIZE`] (from several
/// threads; order is not significant). `dir` restricts the walk to a subdirectory (absolute or relative to the
/// root) with the same rules and the same root-relative output; it yields nothing if that directory is itself
/// ignored. When `is_cancelled` returns true the walk stops promptly, pending batches are dropped and
/// `cancelled` is set in the stats.
#[allow(dead_code)] // the service and the watcher call `walk_dirs`; the tests use this form
pub fn walk(
    config: &WalkConfig,
    dir: Option<&Path>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    on_batch: &(dyn Fn(Vec<String>) + Sync),
) -> Result<WalkStats, String> {
    walk_dirs(config, dir, is_cancelled, on_batch, None)
}

/// [`walk`], also telling `visitor` about directories and symbolic links. The directories are those below the
/// start directory that the walk descends into: not ignored, not a VCS directory, not hidden when
/// `include_hidden` is false, not a symbolic link, valid UTF-8. It is called before the directory's contents
/// are listed. The start directory itself is not reported.
pub fn walk_dirs(
    config: &WalkConfig,
    dir: Option<&Path>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    on_batch: &(dyn Fn(Vec<String>) + Sync),
    visitor: Option<Visitor>,
) -> Result<WalkStats, String> {
    walk_with(config, dir, is_cancelled, on_batch, visitor, true)
}

/// [`walk_dirs`] without the symbolic links: `visitor` is told about them, but their targets, which can be on another
/// disk, are not looked at, and `on_batch` does not get them.
pub fn walk_without_links(
    config: &WalkConfig,
    dir: &Path,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    on_batch: &(dyn Fn(Vec<String>) + Sync),
    visitor: Visitor,
) -> Result<WalkStats, String> {
    walk_with(config, Some(dir), is_cancelled, on_batch, Some(visitor), false)
}

fn walk_with(
    config: &WalkConfig,
    dir: Option<&Path>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    on_batch: &(dyn Fn(Vec<String>) + Sync),
    visitor: Option<Visitor>,
    list_links: bool,
) -> Result<WalkStats, String> {
    let started = Instant::now();
    let extra = build_extra(config)?;
    let start = match dir {
        Some(d) => config.root.join(d),
        None => config.root.clone(),
    };
    let start_rel = rel_string(&config.root, &start)
        .ok_or_else(|| format!("{} is not below the root {}", start.display(), config.root.display()))?;
    let (on_dir, on_link, on_git, recall) =
        visitor.map_or((None, None, None, None), |v| (Some(v.on_dir), Some(v.on_link), Some(v.on_git), v.recall));
    let mut stats = WalkStats::default();
    if !start_rel.is_empty() && IgnoreRules::new(config).recalling(recall.clone()).is_ignored(&start_rel, true) {
        stats.millis = started.elapsed().as_millis() as u64;
        return Ok(stats);
    }

    let files = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let cancelled = AtomicBool::new(false);
    let root = config.root.as_path();

    make_builder(config, &start, extra, on_dir, on_git, recall).build_parallel().run(|| {
        let mut batcher = Batcher { buf: Vec::new(), on_batch, cancelled: &cancelled };
        let (files, skipped, cancelled, on_link) = (&files, &skipped, &cancelled, &on_link);
        Box::new(move |res| {
            if cancelled.load(Ordering::Relaxed) || is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            match res {
                Err(_) => {
                    skipped.fetch_add(1, Ordering::Relaxed);
                }
                Ok(entry) => {
                    if let Some(on_link) = on_link
                        && entry.depth() > 0
                        && entry.path_is_symlink()
                        && let Some(rel) = rel_string(root, entry.path())
                    {
                        on_link(&rel);
                    }
                    if entry.depth() > 0 && (list_links || !entry.path_is_symlink()) && is_file_entry(&entry) {
                        match rel_string(root, entry.path()) {
                            Some(rel) => {
                                files.fetch_add(1, Ordering::Relaxed);
                                batcher.push(rel);
                            }
                            None => {
                                skipped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
            WalkState::Continue
        })
    });

    stats.files = files.load(Ordering::Relaxed);
    stats.skipped = skipped.load(Ordering::Relaxed);
    stats.cancelled = cancelled.load(Ordering::Relaxed);
    stats.millis = started.elapsed().as_millis() as u64;
    Ok(stats)
}

/// The ignore files of a directory that has any lines in them, and of those above it that apply to the same paths.
struct Level {
    /// A directory above the root, named by its canonical path.
    above: bool,
    ignore: Gitignore,
    gitignore: Gitignore,
    exclude: Gitignore,
    /// The next directory up with such files; `None` at the top level of a repository.
    up: Levels,
}

type Levels = Option<Arc<Level>>;

/// A number no earlier call returned.
fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    /// The directory this thread asked about last, with the [`IgnoreRules::stamp`] and what applies to its entries. A
    /// walk asks about all entries of a directory in a row, from several threads at once.
    static LAST: RefCell<Option<(u64, PathBuf, Levels)>> = const { RefCell::new(None) };
}

fn load_file(dir: &Path, file: &Path) -> Gitignore {
    if !file.is_file() {
        return Gitignore::empty();
    }
    let mut b = GitignoreBuilder::new(dir);
    let _ = b.add(file); // partial errors (bad globs) leave the valid lines
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

/// The content of an ignore file; `None` if there is none, or none that can be read.
fn read_rules(file: &Path) -> Option<Vec<u8>> {
    file.is_file().then(|| std::fs::read(file).ok())?
}

/// The rules that [`load_file`] makes of a file with this content.
fn parse_rules(dir: &Path, text: &[u8]) -> Gitignore {
    let mut b = GitignoreBuilder::new(dir);
    let text = text.strip_prefix("\u{feff}".as_bytes()).unwrap_or(text);
    // As the `ignore` crate, up to the first line that is not valid UTF-8, and without the lines that are no globs.
    for line in text.lines().map_while(Result::ok) {
        let _ = b.add_line(None, &line);
    }
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

impl Level {
    /// The levels that apply to the entries of `dir`; `up` gives those of the directory above it.
    fn load(dir: &Path, git: GitEntry, above: bool, up: impl FnOnce() -> Levels) -> Levels {
        let up = if git.top_level() { None } else { up() };
        let ignore = load_file(dir, &dir.join(".ignore"));
        let gitignore = load_file(dir, &dir.join(".gitignore"));
        let exclude = match (git.file, git.exclude) {
            (Some(file), _) => file.exclude.map_or_else(Gitignore::empty, |text| parse_rules(dir, &text)),
            (None, Some(file)) => load_file(dir, &file),
            (None, None) => Gitignore::empty(),
        };
        if ignore.is_empty() && gitignore.is_empty() && exclude.is_empty() {
            return up;
        }
        Some(Arc::new(Level { above, ignore, gitignore, exclude, up }))
    }
}

/// Which ignore files (`.ignore`, `.gitignore`, `.git/info/exclude` and the global git excludes) apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreFiles {
    /// Those of every directory from the top level of the repository downwards, and the global excludes.
    All,
    /// Of the directories above the root only the nearest ones, this many.
    FromAbove(usize),
    None,
}

/// Decide whether a single path (relative to the root, `/`-separated) is excluded, without walking.
///
/// The path is ignored if it or any ancestor directory is excluded by the hidden rule, the VCS directory rule, the
/// extra `ignores`, or the ignore files; the walk uses the same rules. The ignore files of every directory above
/// the path apply up to the top level of the repository that holds it, without a repository up to the file
/// system's root; when the root is reached through a symbolic link, those above the directory it leads to.
/// Per category the deepest directory with a matching rule wins; categories take precedence in the order
/// `.ignore`, `.gitignore`, `.git/info/exclude`, global excludes.
///
/// The global excludes are matched relative to the process's working directory, as in the `ignore` crate. Rules are
/// read at call time, so a file changed between a walk and the call is seen differently; invalid extra `ignores` are
/// treated as absent (`walk` rejects them). Symlinks and file types are not considered, only the name and `is_dir`.
///
/// [`IgnoreRules`] answers the same question with the rule sets cached across calls.
#[allow(dead_code)] // the walks and the watcher keep an `IgnoreRules`; the tests use this form
pub fn is_ignored(config: &WalkConfig, rel_path: &str, is_dir: bool) -> bool {
    IgnoreRules::new(config).is_ignored(rel_path, is_dir)
}

/// The rules that decide which paths are excluded, for walks and for single paths (see [`is_ignored`]), with the
/// ignore files of each directory (and the global excludes) read once and cached until [`IgnoreRules::clear`] or
/// [`IgnoreRules::forget_below`]. The watcher keeps one of these, so a burst of file-system events does not read
/// every ancestor's ignore files once per event.
///
/// The `ignore` crate's walker has such rules too, but it knows no top level of a repository for `.ignore` files, and
/// for the others only when it ignores them outside repositories; and it cannot be asked about a single path.
pub struct IgnoreRules {
    root: PathBuf,
    include_hidden: bool,
    extra: Gitignore,
    ignore_files: IgnoreFiles,
    /// Tells these rules, as they are cached now, from any others.
    stamp: u64,
    /// The root without symbolic links; read from disk with the ignore files. The directories above the root are
    /// those of this form.
    canonical: OnceLock<PathBuf>,
    global: OnceLock<Gitignore>,
    /// What applies to the entries of each directory (absolute path, at or below the root).
    dirs: RwLock<HashMap<PathBuf, Levels>>,
    on_git: Option<OnGit>,
    recall: Option<Recall>,
}

impl IgnoreRules {
    pub fn new(config: &WalkConfig) -> Self {
        let extra = build_extra(config).unwrap_or_else(|_| Gitignore::empty());
        Self::with_extra(config.root.clone(), config.include_hidden, extra, config.ignore_files)
    }

    fn with_extra(root: PathBuf, include_hidden: bool, extra: Gitignore, ignore_files: IgnoreFiles) -> Self {
        IgnoreRules {
            root,
            include_hidden,
            extra,
            ignore_files,
            stamp: unique(),
            canonical: OnceLock::new(),
            global: OnceLock::new(),
            dirs: RwLock::default(),
            on_git: None,
            recall: None,
        }
    }

    /// Tells `on_git` of directories with a `.git` before their rules are read.
    pub fn telling(mut self, on_git: Option<OnGit>) -> Self {
        self.on_git = on_git;
        self
    }

    /// Follows only those `.git` files that `recall` does not know, and tells of no others.
    pub fn recalling(mut self, recall: Option<Recall>) -> Self {
        self.recall = recall;
        self
    }

    /// Forgets every cached rule set.
    pub fn clear(&mut self) {
        self.stamp = unique();
        self.dirs = RwLock::default();
        self.global = OnceLock::new();
        self.canonical = OnceLock::new();
    }

    /// Forgets the cached rule sets of `dir` (absolute) and of the directories below it.
    pub fn forget_below(&mut self, dir: &Path) {
        self.stamp = unique();
        self.dirs.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|d, _| !d.starts_with(dir));
    }

    /// Whether `rel_path` is excluded; see [`is_ignored`].
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let mut comps = rel_path.split('/').filter(|c| !c.is_empty() && *c != ".").peekable();
        let mut current = self.root.clone();
        while let Some(comp) = comps.next() {
            current.push(comp);
            if self.excludes(&current, comps.peek().is_some() || is_dir) {
                return true;
            }
        }
        false
    }

    /// Whether `path` (absolute, below the root) is excluded, given that the directories above it are not.
    fn excludes(&self, path: &Path, is_dir: bool) -> bool {
        let name = path.file_name().unwrap_or_default();
        if !self.include_hidden && name.as_encoded_bytes().first() == Some(&b'.') {
            return true;
        }
        if is_dir && name.to_str().is_some_and(|n| VCS_DIRS.contains(&n)) {
            return true;
        }
        if self.extra.matched(path, is_dir).is_ignore() {
            return true;
        }
        let Some(dir) = path.parent().filter(|_| self.ignore_files != IgnoreFiles::None) else { return false };
        LAST.with_borrow_mut(|last| {
            last.take_if(|(stamp, d, _)| *stamp != self.stamp || d.as_os_str() != dir.as_os_str());
            let (_, _, levels) = last.get_or_insert_with(|| (self.stamp, dir.to_path_buf(), self.levels(dir)));
            self.ignored_by(levels, path, is_dir)
        })
    }

    /// Whether the ignore files `levels` or the global excludes exclude `path`.
    fn ignored_by(&self, levels: &Levels, path: &Path, is_dir: bool) -> bool {
        let mut canonical = None;
        let mut first = |pick: fn(&Level) -> &Gitignore| {
            let mut next = levels;
            while let Some(level) = next {
                let path = if level.above {
                    &**canonical.get_or_insert_with(|| {
                        path.strip_prefix(&self.root).map_or_else(|_| path.to_path_buf(), |p| self.canonical().join(p))
                    })
                } else {
                    path
                };
                let m = pick(level).matched(path, is_dir);
                if !m.is_none() {
                    return Some(m.is_ignore());
                }
                next = &level.up;
            }
            None
        };
        first(|l| &l.ignore)
            .or_else(|| first(|l| &l.gitignore))
            .or_else(|| first(|l| &l.exclude))
            .unwrap_or_else(|| self.global.get_or_init(|| Gitignore::global().0).matched(path, is_dir).is_ignore())
    }

    /// Whether whatever is in `dir` is excluded.
    fn hide_all_of(&self, dir: &Path) -> bool {
        let kept = |entry: std::io::Result<std::fs::DirEntry>| {
            entry.is_ok_and(|e| {
                let name = e.file_name();
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                name != ".gitignore" && name != ".ignore" && !self.excludes(&e.path(), is_dir)
            })
        };
        self.hide_every_name(&self.levels(dir), dir)
            && std::fs::read_dir(dir).is_ok_and(|mut entries| !entries.any(kept))
    }

    /// Whether `levels` exclude every name in `dir`, but for exceptions.
    fn hide_every_name(&self, levels: &Levels, dir: &Path) -> bool {
        // A name that only a rule for every name matches.
        let any = dir.join("\u{1}quarry\u{1}");
        self.ignored_by(levels, &any, false) && self.ignored_by(levels, &any, true)
    }

    pub fn ignore_files(&self) -> IgnoreFiles {
        self.ignore_files
    }

    /// Applies other ignore files from now on.
    pub fn use_ignore_files(&mut self, ignore_files: IgnoreFiles) {
        self.ignore_files = ignore_files;
        self.clear();
    }

    fn canonical(&self) -> &Path {
        self.canonical.get_or_init(|| self.root.canonicalize().unwrap_or_else(|_| self.root.clone()))
    }

    /// What applies to the entries of `dir`, at or below the root.
    fn levels(&self, dir: &Path) -> Levels {
        if let Some(levels) = self.dirs.read().unwrap_or_else(|e| e.into_inner()).get(dir) {
            return levels.clone();
        }
        let recalled = self.recall.as_ref().and_then(|recall| {
            let is_file = std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_file());
            is_file.then(|| recall(&rel_string(&self.root, dir)?))?
        });
        let is_news = recalled.is_none();
        let git = recalled.map_or_else(|| git_entry(dir), GitEntry::from);
        if let (Some(tell), Some(state)) = (self.on_git.as_ref().filter(|_| is_news), git.state)
            && let Some(rel) = rel_string(&self.root, dir)
        {
            tell(&rel, state, git.file.clone());
        }
        let levels = Level::load(dir, git, false, || match dir.parent() {
            Some(parent) if dir != self.root && dir.starts_with(&self.root) => self.levels(parent),
            _ => match self.ignore_files {
                IgnoreFiles::FromAbove(dirs) => levels_above(self.canonical(), dirs),
                _ => levels_above(self.canonical(), usize::MAX),
            },
        });
        self.dirs.write().unwrap_or_else(|e| e.into_inner()).insert(dir.to_path_buf(), levels.clone());
        levels
    }
}

/// What the nearest `dirs` directories above `dir` contribute.
fn levels_above(dir: &Path, dirs: usize) -> Levels {
    let dirs = dirs.checked_sub(1)?;
    dir.parent().and_then(|parent| Level::load(parent, git_entry(parent), true, || levels_above(parent, dirs)))
}

/// The ignore files to use for the directory `dir`, so that those that hide all of it do not leave it empty.
///
/// All of them, unless they exclude it or a directory above it, or whatever is in one of these, as `dist/*` does. Then
/// those above the topmost such directory do not apply, but those from there down to `dir` and below do, as in a
/// project in an ignored `build/`. When these hide `dir` again, as when that project ignores its `target/`, the same is
/// done with them, and so on, at last with only those of `dir` and below. When these hide everything too, like the `*`
/// that build tools write into their directory, none applies.
///
/// So a directory gets the files that the index of a directory above it has there, if any. The exception is an index
/// for which none applies: a directory in it still keeps its own.
///
/// `named` is for a directory that somebody chose for one listing or search. Without it, for a project that is
/// followed, only what is above `dir` can lead to anything but `All`: its own `*` is a decision about the project.
///
/// Rules for some names (`*.o`) do not hide everything, nor does a rule for everything with an exception for something
/// that is there (`!.gitkeep`); an exception for the ignore file itself does not count. In a repository the global
/// excludes can hide everything as well. No directory is listed unless a rule matches every name.
pub fn ignore_files_for(dir: &Path, named: bool) -> IgnoreFiles {
    let Ok(dir) = dir.canonicalize() else { return IgnoreFiles::All };
    let repository = dir.ancestors().find(|d| git_entry(d).top_level());
    let Some(top) = repository.or(dir.ancestors().last()) else { return IgnoreFiles::All };
    let rules = |root: &Path, ignore_files| {
        let rules = IgnoreRules::with_extra(root.to_path_buf(), true, Gitignore::empty(), ignore_files);
        if repository.is_none() {
            // The global excludes are about what is in repositories; `build/` there says nothing about `~/build`.
            let _ = rules.global.set(Gitignore::empty());
        }
        rules
    };
    // From the directory below `above` down to `dir`.
    let below = |above: &Path| {
        let mut dirs: Vec<&Path> = dir.ancestors().take_while(|d| *d != above).collect();
        dirs.reverse();
        dirs
    };
    let all = rules(top, IgnoreFiles::All);
    let hidden_from_above = |d: &Path| {
        let names = || d.parent().is_some_and(|parent| all.hide_every_name(&all.levels(parent), d));
        all.excludes(d, true) || (names() && all.hide_all_of(d))
    };
    let below_top = below(top);
    let mut start = match below_top.iter().copied().find(|d| hidden_from_above(d)) {
        Some(start) => start,
        None if named && all.hide_all_of(&dir) => &dir,
        None => return IgnoreFiles::All,
    };
    loop {
        let rest = rules(start, IgnoreFiles::FromAbove(0));
        let below_start = below(start);
        match below_start.iter().copied().find(|d| rest.excludes(d, true) || rest.hide_all_of(d)) {
            Some(next) => start = next,
            None if start == dir && rest.hide_all_of(&dir) => return IgnoreFiles::None,
            None => return IgnoreFiles::FromAbove(below_start.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use tempfile::TempDir;

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn cfg(root: &Path, include_hidden: bool, ignores: &[&str]) -> WalkConfig {
        WalkConfig {
            root: root.to_path_buf(),
            include_hidden,
            ignores: ignores.iter().map(|s| s.to_string()).collect(),
            ignore_files: IgnoreFiles::All,
        }
    }

    fn run(config: &WalkConfig, dir: Option<&Path>) -> (BTreeSet<String>, WalkStats, Vec<usize>) {
        let out = Mutex::new((BTreeSet::new(), Vec::new()));
        let stats = walk(config, dir, &|| false, &|batch| {
            let mut g = out.lock().unwrap();
            g.1.push(batch.len());
            g.0.extend(batch);
        })
        .unwrap();
        let (set, sizes) = out.into_inner().unwrap();
        (set, stats, sizes)
    }

    fn paths(config: &WalkConfig) -> BTreeSet<String> {
        run(config, None).0
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// Single-threaded reference walk with the same builder.
    fn reference(config: &WalkConfig) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for res in make_builder(config, &config.root, build_extra(config).unwrap(), None, None, None).build() {
            let e = res.unwrap();
            if e.depth() > 0 && is_file_entry(&e) {
                out.insert(rel_string(&config.root, e.path()).unwrap());
            }
        }
        out
    }

    #[test]
    fn matches_single_threaded_reference() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "*.log\n/build/\n");
        for a in 0..8 {
            write(r, &format!("d{a}/.gitignore"), "gen_*\n!keep.log\n");
            for b in 0..5 {
                for f in 0..10 {
                    write(r, &format!("d{a}/s{b}/f{f}.rs"), "x");
                    write(r, &format!("d{a}/s{b}/gen_{f}.rs"), "x");
                    write(r, &format!("d{a}/s{b}/f{f}.log"), "x");
                }
                write(r, &format!("d{a}/s{b}/keep.log"), "x");
                write(r, &format!("d{a}/s{b}/.hid{b}"), "x");
            }
        }
        write(r, "build/out.o", "x");
        let c = cfg(r, true, &["s3/", "*.tmp"]);
        let got = paths(&c);
        assert!(got.len() > 300, "{}", got.len());
        assert_eq!(got, reference(&c));
        let c = cfg(r, false, &[]);
        assert_eq!(paths(&c), reference(&c));
        assert!(!paths(&c).iter().any(|p| p.contains(".hid")));
    }

    #[test]
    fn gitignore_levels_and_negation() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "*.log\nout/\n");
        write(r, "a/.gitignore", "!keep.log\nsecret.txt\n");
        write(r, "a/keep.log", "");
        write(r, "a/drop.log", "");
        write(r, "a/secret.txt", "");
        write(r, "a/b/secret.txt", "");
        write(r, "b/secret.txt", "");
        write(r, "out/x", "");
        write(r, "a/out/x", "");
        assert_eq!(paths(&cfg(r, true, &[])), set(&[".gitignore", "a/.gitignore", "a/keep.log", "b/secret.txt"]));
    }

    #[test]
    fn dot_ignore_and_git_info_exclude() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".ignore", "zz_ignored_by_dot_ignore\n");
        write(r, ".git/info/exclude", "zz_excluded\n");
        write(r, "zz_ignored_by_dot_ignore", "");
        write(r, "sub/zz_ignored_by_dot_ignore", "");
        write(r, "sub/zz_excluded", "");
        write(r, "zz_excluded", "");
        write(r, "plain", "");
        // No real repository: the exclude file is honoured because a `.git` entry exists.
        assert_eq!(paths(&cfg(r, true, &[])), set(&[".ignore", "plain"]));
    }

    /// `.git` is a file in a linked worktree and in a submodule; the `info/exclude` it leads to applies.
    #[test]
    fn info_exclude_of_linked_worktrees_and_submodules() {
        let t = TempDir::new().unwrap();
        // A main repository with a linked worktree beside it, which holds a submodule.
        write(t.path(), "main/.git/info/exclude", "*.ex\n!kept.ex\n/anchored\ndir.ex2/\nlisted\n");
        write(t.path(), "main/.git/worktrees/w/commondir", "../..\n");
        write(t.path(), "main/.git/worktrees/w/modules/m/info/exclude", "*.subex\n");
        let r = t.path().join("w");
        let main = t.path().join("main/.git");
        write(&r, ".git", &format!("gitdir: {}\n", main.join("worktrees/w").display()));
        write(&r, "sub/m/.git", "gitdir: ../../../main/.git/worktrees/w/modules/m\n");
        write(&r, ".gitignore", "!listed\n");
        let files = [
            ".git",
            ".gitignore",
            "a.ex",
            "a.subex",
            "kept.ex",
            "anchored",
            "listed",
            "dir.ex2/f",
            "sub/anchored",
            "sub/b.ex",
            "sub/m/.git",
            "sub/m/c.ex",
            "sub/m/c.subex",
            "sub/m/deep/d.subex",
            "sub/m/deep/seen",
        ];
        for file in files.iter().filter(|f| !f.ends_with(".git") && !f.ends_with(".gitignore")) {
            write(&r, file, "");
        }
        let want =
            [".git", ".gitignore", "a.subex", "kept.ex", "listed", "sub/anchored", "sub/m/.git", "sub/m/deep/seen"];
        let c = cfg(&r, true, &[]);
        assert_eq!(paths(&c), set(&want));
        assert_rules_agree(&c, &files);
        // A walk of a part, and a root below the directory with the `.git` file.
        assert_eq!(run(&c, Some(Path::new("sub/m/deep"))).0, set(&["sub/m/deep/seen"]));
        let below = cfg(&r.join("sub"), true, &[]);
        assert_eq!(paths(&below), set(&["anchored", "m/.git", "m/deep/seen"]));
        assert_rules_agree(
            &below,
            &["anchored", "b.ex", "m/.git", "m/c.ex", "m/c.subex", "m/deep/d.subex", "m/deep/seen"],
        );
        // The walk of other callers, with and without ignore files.
        assert_eq!(walker_files(&opts(&r, true, true, &[]), None), set(&want));
        assert_eq!(walker_files(&opts(&r, true, false, &[]), None), set(&files));
        // `.git` files that lead nowhere change nothing.
        for content in ["", "gitdir: ", "gitdir: /nowhere\n", "something else"] {
            write(&r, ".git", content);
            assert!(paths(&c).contains("a.ex"), "{content:?}");
        }
    }

    /// The text of an ignore file gives the rules that the `ignore` crate reads from it.
    #[test]
    fn rules_of_a_text_are_those_of_the_file() {
        let t = TempDir::new().unwrap();
        let file = t.path().join("exclude");
        let texts: [&[u8]; 6] = [
            b"",
            b"*.a\n!keep.a\n# *.b\n/top\ndir/\n",
            b"\xef\xbb\xbf*.a\r\n*.b\r\n",
            b"[z-a]\n*.b",
            b"*.a\n\xff\n*.b\n",
            b"\\#x\nspace \n*.b\\ \n",
        ];
        for text in texts {
            std::fs::write(&file, text).unwrap();
            let (want, got) = (load_file(t.path(), &file), parse_rules(t.path(), &read_rules(&file).unwrap()));
            assert_eq!((got.num_ignores(), got.num_whitelists()), (want.num_ignores(), want.num_whitelists()));
            for name in ["x.a", "keep.a", "x.b", "top", "sub/top", "dir", "#x", "space", "x.b ", "z"] {
                for is_dir in [false, true] {
                    let is_ignored = |rules: &Gitignore| rules.matched(t.path().join(name), is_dir).is_ignore();
                    assert_eq!(is_ignored(&got), is_ignored(&want), "{name} {:?}", String::from_utf8_lossy(text));
                }
            }
        }
        assert_eq!(read_rules(t.path()), None);
        assert_eq!(read_rules(&t.path().join("missing")), None);
    }

    #[test]
    fn extra_ignores() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, "a.min.js", "");
        write(r, "src/b.min.js", "");
        write(r, "src/b.js", "");
        write(r, "vendor/x.js", "");
        write(r, "src/vendor/y.js", "");
        let got = paths(&cfg(r, true, &["*.min.js", "/vendor/", "# comment", ""]));
        assert_eq!(got, set(&["src/b.js", "src/vendor/y.js"]));
        assert!(walk(&cfg(r, true, &["[z-a]"]), None, &|| false, &|_| {}).is_err());
    }

    #[test]
    fn hidden_on_and_off() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".env", "");
        write(r, ".config/app.toml", "");
        write(r, "src/.hidden", "");
        write(r, "src/main.rs", "");
        assert_eq!(paths(&cfg(r, true, &[])), set(&[".env", ".config/app.toml", "src/.hidden", "src/main.rs"]));
        assert_eq!(paths(&cfg(r, false, &[])), set(&["src/main.rs"]));
    }

    /// Every file below the root (as `dirs` and `files` name them) is listed by the walk exactly if
    /// [`IgnoreRules`] does not exclude it.
    fn assert_rules_agree(config: &WalkConfig, files: &[&str]) {
        let walked = paths(config);
        let rules = IgnoreRules::new(config);
        let allowed: BTreeSet<String> =
            files.iter().filter(|f| !rules.is_ignored(f, false)).map(|f| f.to_string()).collect();
        assert_eq!(allowed, walked);
    }

    /// With hidden files off, an ignore file does not bring one back.
    #[test]
    fn whitelisted_hidden_files_stay_hidden() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        let files = [".gitignore", ".env", ".github/ci.yml", ".other/x", "seen", "sub/.keep"];
        for file in files {
            write(r, file, "");
        }
        write(r, ".gitignore", "!.github\n!.env\n!.keep\n");
        assert_eq!(paths(&cfg(r, false, &[])), set(&["seen"]));
        assert_rules_agree(&cfg(r, false, &[]), &files);
        assert_rules_agree(&cfg(r, true, &[]), &files);
    }

    /// Rules above the root apply, the deepest one wins, and lines with a slash are relative to their directory.
    #[test]
    fn ignore_files_above_the_root() {
        let t = TempDir::new().unwrap();
        write(t.path(), ".gitignore", "*.log\n*.tmp\n/up/p/anchored\n");
        write(t.path(), "up/.gitignore", "!keep.log\n");
        write(t.path(), "up/.ignore", "never\n");
        let r = t.path().join("up/p");
        let files = ["a.log", "keep.log", "x.tmp", "anchored", "never", "sub/anchored", "sub/b.log", "seen"];
        for file in files {
            write(&r, file, "");
        }
        assert_eq!(paths(&cfg(&r, true, &[])), set(&["keep.log", "sub/anchored", "seen"]));
        assert_rules_agree(&cfg(&r, true, &[]), &files);
    }

    /// Above a root that is a symbolic link, the ignore files of the directories above its target apply, not
    /// those next to the link.
    #[cfg(unix)]
    #[test]
    fn ignore_files_above_a_symlinked_root() {
        let t = TempDir::new().unwrap();
        write(t.path(), "real/.gitignore", "*.real\n/p/anchored\n");
        write(t.path(), "links/.gitignore", "*.link\n");
        write(t.path(), "real/p/.gitignore", "*.own\n/sub/own-anchored\n");
        let r = t.path().join("links/p");
        std::os::unix::fs::symlink("../real/p", &r).unwrap();
        let files =
            [".gitignore", "a.real", "a.link", "a.own", "anchored", "sub/own-anchored", "sub/b.real", "sub/b.link"];
        for file in files.iter().skip(1) {
            write(&r, file, "");
        }
        let c = cfg(&r, true, &["*.extra"]);
        assert_eq!(paths(&c), set(&[".gitignore", "a.link", "sub/b.link"]));
        assert_rules_agree(&c, &files);
        assert_eq!(run(&c, Some(Path::new("sub"))).0, set(&["sub/b.link"]));
    }

    #[test]
    fn vcs_dirs_excluded_at_depth() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        for v in VCS_DIRS {
            write(r, &format!("{v}/x"), "");
            write(r, &format!("a/b/{v}/x"), "");
        }
        write(r, "a/b/ok", "");
        assert_eq!(paths(&cfg(r, true, &[])), set(&["a/b/ok"]));
    }

    #[test]
    fn relative_slash_paths() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, "top", "");
        write(r, "a/b/c.txt", "");
        let (got, stats, _) = run(&cfg(r, true, &[]), None);
        assert_eq!(got, set(&["top", "a/b/c.txt"]));
        assert_eq!(stats.files, 2);
        assert_eq!(stats.skipped, 0);
        assert!(!stats.cancelled);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_not_followed() {
        use std::os::unix::fs::symlink;
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, "real/f.txt", "");
        write(r, "file.txt", "");
        symlink("file.txt", r.join("link_to_file")).unwrap();
        symlink("real", r.join("link_to_dir")).unwrap();
        symlink("missing", r.join("dangling")).unwrap();
        // loop
        symlink(".", r.join("real/loop")).unwrap();
        let (got, stats, _) = run(&cfg(r, true, &[]), None);
        assert_eq!(got, set(&["real/f.txt", "file.txt", "link_to_file"]));
        assert_eq!(stats.skipped, 0);
    }

    /// Linux, since the file system of macOS refuses such names.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_names_skipped_and_counted() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, "good", "");
        std::fs::write(r.join(OsStr::from_bytes(b"bad_\xff\xfe")), "").unwrap();
        std::fs::create_dir(r.join(OsStr::from_bytes(b"dir_\xff"))).unwrap();
        std::fs::write(r.join(OsStr::from_bytes(b"dir_\xff")).join("inner"), "").unwrap();
        let (got, stats, _) = run(&cfg(r, true, &[]), None);
        assert_eq!(got, set(&["good"]));
        assert_eq!(stats.skipped, 2); // the bad file and the inner file below the bad dir
        assert_eq!(stats.files, 1);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_counted() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, "ok", "");
        write(r, "locked/x", "");
        let locked = r.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&locked).is_ok(); // running as root
        let (got, stats, _) = run(&cfg(r, true, &[]), None);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert_eq!(got, set(&["ok"]));
            assert_eq!(stats.skipped, 1);
        }
    }

    #[test]
    fn cancelled_from_the_start() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        for i in 0..200 {
            write(r, &format!("d{}/f{i}", i % 10), "");
        }
        let n = AtomicUsize::new(0);
        let stats = walk(&cfg(r, true, &[]), None, &|| true, &|b| {
            n.fetch_add(b.len(), Ordering::Relaxed);
        })
        .unwrap();
        assert!(stats.cancelled);
        assert_eq!(n.load(Ordering::Relaxed), 0);
        assert_eq!(stats.files, 0);
    }

    #[test]
    fn cancelled_midway_stops() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        for i in 0..3000 {
            write(r, &format!("d{}/f{i}", i % 30), "");
        }
        let calls = AtomicUsize::new(0);
        let seen = AtomicUsize::new(0);
        let stats = walk(&cfg(r, true, &[]), None, &|| calls.fetch_add(1, Ordering::Relaxed) >= 500, &|b| {
            seen.fetch_add(b.len(), Ordering::Relaxed);
        })
        .unwrap();
        assert!(stats.cancelled);
        assert!(stats.files < 3000, "{}", stats.files);
    }

    #[test]
    fn batches_at_most_1000() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        for i in 0..2300 {
            write(r, &format!("d{}/f{i}", i % 7), "");
        }
        let (got, stats, sizes) = run(&cfg(r, true, &[]), None);
        assert_eq!(got.len(), 2300);
        assert_eq!(stats.files, 2300);
        assert!(sizes.iter().all(|&s| (1..=BATCH_SIZE).contains(&s)), "{sizes:?}");
        assert_eq!(sizes.iter().sum::<usize>(), 2300);
    }

    #[test]
    fn subdirectory_walk() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "*.log\n");
        write(r, "a/.gitignore", "gen\n");
        write(r, "a/b/x.rs", "");
        write(r, "a/b/x.log", "");
        write(r, "a/b/gen", "");
        write(r, "a/b/skip.dat", "");
        write(r, "a/other", "");
        write(r, "z", "");
        let c = cfg(r, true, &["*.dat"]);
        let want = set(&["a/b/x.rs"]);
        assert_eq!(run(&c, Some(Path::new("a/b"))).0, want);
        assert_eq!(run(&c, Some(&r.join("a/b"))).0, want);
        assert_eq!(run(&c, Some(Path::new("a"))).0, set(&["a/.gitignore", "a/b/x.rs", "a/other"]));
        // outside the root is an error; an ignored directory yields nothing
        assert!(walk(&c, Some(Path::new("../elsewhere")), &|| false, &|_| {}).is_err());
        write(r, "a/ign/q", "");
        let c2 = cfg(r, true, &["ign/"]);
        assert!(run(&c2, Some(Path::new("a/ign"))).0.is_empty());
    }

    #[test]
    fn is_ignored_agrees_with_walker() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "*.log\n/build/\nzz_root_only\n");
        write(r, ".ignore", "zz_dot_ignore\n");
        write(r, ".git/info/exclude", "zz_excluded\n");
        write(r, "a/.gitignore", "!keep.log\nzz_a\n");
        write(r, "a/b/.ignore", "!zz_dot_ignore\n");
        let files = [
            "a/keep.log",
            "a/drop.log",
            "a/zz_a",
            "a/b/zz_a",
            "zz_a",
            "build/out.o",
            "a/build/out.o",
            "zz_root_only",
            "a/zz_root_only",
            "zz_dot_ignore",
            "a/zz_dot_ignore",
            "a/b/zz_dot_ignore",
            "zz_excluded",
            "a/b/zz_excluded",
            "a/b/.hidden",
            ".hid/f",
            "src/main.rs",
            "src/min.js",
            "src/vendor/v.js",
            "x/.git/config",
            "x/.svn/entries",
            "x/y.tmp",
            "plain",
        ];
        for f in files {
            write(r, f, "");
        }
        for hidden in [true, false] {
            let c = cfg(r, hidden, &["*.js", "!min.js", "vendor/", "*.tmp"]);
            let walked = paths(&c);
            assert_eq!(walked, reference(&c));
            let mut dirs = BTreeSet::new();
            for f in files {
                let mut p = f;
                while let Some((parent, _)) = p.rsplit_once('/') {
                    dirs.insert(parent.to_string());
                    p = parent;
                }
                assert_eq!(!is_ignored(&c, f, false), walked.contains(f), "file {f} hidden={hidden}");
            }
            for d in &dirs {
                // a directory is ignored iff no file below it was walked, given each has a file
                let any = walked.iter().any(|w| w.starts_with(&format!("{d}/")));
                if is_ignored(&c, d, true) {
                    assert!(!any, "dir {d} ignored but has walked files");
                }
            }
            assert!(is_ignored(&c, "x/.git", true));
            assert!(is_ignored(&c, "build", true));
            assert!(!is_ignored(&c, "a", true));
            assert!(!is_ignored(&c, "", true));
        }
    }

    #[test]
    fn ignore_rules_cache() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "*.zz1\n");
        write(r, "a/.gitignore", "gen\n");
        let c = cfg(r, true, &["*.tmp"]);
        let mut rules = IgnoreRules::new(&c);
        for (p, d) in [("x.zz1", false), ("a/gen", false), ("a/b/gen", true), ("a/x.tmp", false), ("a/ok", false)] {
            assert_eq!(rules.is_ignored(p, d), is_ignored(&c, p, d), "{p}");
        }
        // Cached: a changed ignore file is not seen until the cache is cleared.
        write(r, ".gitignore", "*.zz2\n");
        assert!(rules.is_ignored("x.zz1", false));
        assert!(!rules.is_ignored("x.zz2", false));
        rules.clear();
        assert!(!rules.is_ignored("x.zz1", false));
        assert!(rules.is_ignored("x.zz2", false));
        // Forgetting a directory reloads it and the directories below it only.
        write(r, "a/.gitignore", "other\n");
        write(r, ".gitignore", "*.zz3\n");
        rules.forget_below(&r.join("a"));
        assert!(!rules.is_ignored("a/gen", false));
        assert!(rules.is_ignored("a/other", false));
        assert!(rules.is_ignored("a/y.zz2", false)); // the root's rules are still the cached ones
    }

    #[test]
    fn walk_dirs_reports_descended_directories() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "build/\n");
        for f in ["a/b/f", "a/c/f", "build/x/f", ".hid/f", ".git/f", "skip/f", "top"] {
            write(r, f, "");
        }
        let run_dirs = |c: &WalkConfig, dir: Option<&Path>| {
            let dirs = Arc::new(Mutex::new(BTreeSet::new()));
            let sink = dirs.clone();
            let on_dir: OnPath = Arc::new(move |d: &str| {
                sink.lock().unwrap().insert(d.to_string());
            });
            let visitor =
                Visitor { on_dir, on_link: Arc::new(|_: &str| {}), on_git: Arc::new(|_, _, _| {}), recall: None };
            walk_dirs(c, dir, &|| false, &|_| {}, Some(visitor)).unwrap();
            dirs.lock().unwrap().clone()
        };
        assert_eq!(run_dirs(&cfg(r, true, &["skip/"]), None), set(&["a", "a/b", "a/c", ".hid"]));
        assert_eq!(run_dirs(&cfg(r, false, &[]), None), set(&["a", "a/b", "a/c", "skip"]));
        assert_eq!(run_dirs(&cfg(r, true, &[]), Some(Path::new("a"))), set(&["a/b", "a/c"]));
    }

    #[test]
    fn is_ignored_basic() {
        let t = TempDir::new().unwrap();
        let r = t.path();
        write(r, ".gitignore", "zz_target/\n");
        let c = cfg(r, false, &["*.bak"]);
        assert!(is_ignored(&c, "zz_target", true));
        assert!(!is_ignored(&c, "zz_target", false));
        assert!(is_ignored(&c, "zz_target/deep/file.rs", false));
        assert!(is_ignored(&c, "a/b.bak", false));
        assert!(is_ignored(&c, ".hidden", false));
        assert!(is_ignored(&c, "a/.git", true));
        assert!(!is_ignored(&c, "a/b.rs", false));
        assert!(!is_ignored(&cfg(r, true, &[]), ".hidden", false));
    }

    fn opts(root: &Path, include_hidden: bool, use_ignore_files: bool, ignores: &[&str]) -> WalkOptions {
        WalkOptions {
            root: root.to_path_buf(),
            include_hidden,
            ignores: ignores.iter().map(|s| s.to_string()).collect(),
            ignore_files: if use_ignore_files { IgnoreFiles::All } else { IgnoreFiles::None },
            types: None,
        }
    }

    /// Relative paths of the file entries `walker` yields.
    fn walker_files(options: &WalkOptions, filter: Option<EntryFilter>) -> BTreeSet<String> {
        let out = Mutex::new(BTreeSet::new());
        walker(options, filter).unwrap().run(|| {
            Box::new(|res| {
                let entry = res.unwrap();
                if entry.depth() > 0
                    && is_file_entry(&entry)
                    && let Some(rel) = rel_string(&options.root, entry.path())
                {
                    out.lock().unwrap().insert(rel);
                }
                WalkState::Continue
            })
        });
        out.into_inner().unwrap()
    }

    fn ignore_tree() -> TempDir {
        let dir = TempDir::new().unwrap();
        let r = dir.path();
        write(r, ".gitignore", "*.log\n");
        write(r, ".ignore", "secret.txt\n");
        write(r, "a.rs", "");
        write(r, "a.log", "");
        write(r, "secret.txt", "");
        write(r, ".hidden", "");
        write(r, ".git/config", "");
        write(r, "sub/.gitignore", "local.txt\n");
        write(r, "sub/local.txt", "");
        write(r, "sub/b.rs", "");
        write(r, "sub/.git/HEAD", "");
        write(r, "sub/x.tmp", "");
        write(r, "sub/deep/c.rs", "");
        write(r, "sub/deep/.hg/data", "");
        write(r, "sub/.svn", "plain file");
        dir
    }

    #[test]
    fn walker_defaults_equal_the_index() {
        let dir = ignore_tree();
        for hidden in [true, false] {
            let config = cfg(dir.path(), hidden, &["*.tmp"]);
            let (expected, _, _) = run(&config, None);
            let got = walker_files(&opts(dir.path(), hidden, true, &["*.tmp"]), None);
            assert_eq!(got, expected, "include_hidden={hidden}");
            assert!(!got.is_empty());
        }
    }

    #[test]
    fn walker_without_ignore_files() {
        let dir = ignore_tree();
        let got = walker_files(&opts(dir.path(), true, false, &["*.tmp"]), None);
        assert_eq!(
            got,
            set(&[
                ".gitignore",
                ".hidden",
                ".ignore",
                "a.log",
                "a.rs",
                "secret.txt",
                "sub/.gitignore",
                "sub/.svn",
                "sub/b.rs",
                "sub/deep/c.rs",
                "sub/local.txt",
            ])
        );
    }

    #[test]
    fn walker_hidden_option() {
        let dir = ignore_tree();
        let got = walker_files(&opts(dir.path(), false, false, &[]), None);
        assert!(got.contains("a.rs") && got.contains("a.log") && got.contains("sub/x.tmp"));
        assert!(!got.iter().any(|p| p.split('/').any(|c| c.starts_with('.'))), "{got:?}");
    }

    #[test]
    fn walker_types() {
        let dir = ignore_tree();
        let mut tb = ignore::types::TypesBuilder::new();
        tb.add_defaults();
        tb.select("rust");
        let mut options = opts(dir.path(), true, true, &[]);
        options.types = Some(tb.build().unwrap());
        assert_eq!(walker_files(&options, None), set(&["a.rs", "sub/b.rs", "sub/deep/c.rs"]));
    }

    #[test]
    fn walker_types_do_not_bring_hidden_files_back() {
        let t = TempDir::new().unwrap();
        for file in [".hidden.txt", "seen.txt", ".hd/x.txt", "sub/y.txt", "sub/.z.txt", "other.rs"] {
            write(t.path(), file, "");
        }
        let mut tb = ignore::types::TypesBuilder::new();
        tb.add("text", "*.txt").unwrap();
        tb.select("text");
        let types = tb.build().unwrap();
        let mut options = opts(t.path(), false, true, &[]);
        options.types = Some(types.clone());
        assert_eq!(walker_files(&options, None), set(&["seen.txt", "sub/y.txt"]));
        let mut options = opts(t.path(), true, true, &[]);
        options.types = Some(types);
        assert_eq!(
            walker_files(&options, None),
            set(&[".hd/x.txt", ".hidden.txt", "seen.txt", "sub/.z.txt", "sub/y.txt"])
        );
    }

    #[test]
    fn walker_filter() {
        let dir = ignore_tree();
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let log = Arc::clone(&seen);
        let filter: EntryFilter = Arc::new(move |rel, is_dir| {
            log.lock().unwrap().push((rel.to_string(), is_dir));
            rel != "sub/deep" && rel != "a.rs"
        });
        let got = walker_files(&opts(dir.path(), true, true, &["*.tmp"]), Some(filter));
        assert_eq!(got, set(&[".gitignore", ".hidden", ".ignore", "sub/.gitignore", "sub/.svn", "sub/b.rs"]));
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&("sub".to_string(), true)));
        assert!(seen.contains(&("sub/deep".to_string(), true)));
        assert!(seen.contains(&("sub/b.rs".to_string(), false)));
        assert!(seen.contains(&("a.rs".to_string(), false)));
        assert!(!seen.iter().any(|(p, _)| p.starts_with("sub/deep/")), "{seen:?}");
        assert!(
            !seen.iter().any(|(p, _)| p.is_empty() || p.starts_with('/') || p.starts_with("./") || p.contains('\\'))
        );
        assert!(!seen.iter().any(|(p, _)| p == ".git" || p.starts_with(".git/")), "VCS dirs never reach the filter");
    }

    #[test]
    fn walker_invalid_ignores() {
        let dir = TempDir::new().unwrap();
        let config = cfg(dir.path(), true, &["[z-a]"]);
        let expected = check_ignores(&config).unwrap_err();
        let err = walker(&opts(dir.path(), true, true, &["[z-a]"]), None).err().unwrap();
        assert_eq!(err, expected);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// The untracked files below `dir` that git does not ignore. Git names only the directory of a repository inside
    /// another one, so it is asked again in there.
    fn git_files(dir: &Path) -> BTreeSet<String> {
        let mut files = BTreeSet::new();
        for path in git(dir, &["ls-files", "-z", "-co", "--exclude-standard"]).split('\0').filter(|p| !p.is_empty()) {
            match path.strip_suffix('/') {
                Some(nested) => {
                    files.extend(git_files(&dir.join(nested)).into_iter().map(|f| format!("{nested}/{f}")));
                }
                None => {
                    files.insert(path.to_string());
                }
            }
        }
        files
    }

    /// Above the top level of a repository no ignore file applies; below it all do, also above the root.
    #[test]
    fn ignore_files_above_a_repository() {
        let t = TempDir::new().unwrap();
        write(t.path(), ".gitignore", "*\n");
        write(t.path(), ".ignore", "*\n");
        let top = t.path().join("home/p");
        for file in ["a", "x.zz", "sub/b", "sub/x.zz", "sub/x.own", "sub/deep/c", "sub/deep/anchored"] {
            write(&top, file, "");
        }
        write(&top, ".gitignore", "*.zz\n/sub/deep/anchored\n");
        write(&top, "sub/.gitignore", "*.own\n");
        let c = cfg(&top, true, &[]);
        assert_eq!(paths(&c), set(&[]));
        // A `.git` without a repository changes nothing.
        std::fs::create_dir(top.join(".git")).unwrap();
        assert_eq!(paths(&c), set(&[]));
        git(&top, &["init", "-q"]);
        let all = ["a", "x.zz", ".gitignore", "sub/.gitignore", "sub/b", "sub/x.zz", "sub/x.own", "sub/deep/c"];
        assert_eq!(paths(&c), set(&["a", ".gitignore", "sub/.gitignore", "sub/b", "sub/deep/c"]));
        assert_rules_agree(&c, &all);
        assert_eq!(run(&c, Some(Path::new("sub/deep"))).0, set(&["sub/deep/c"]));
        // Roots below the top level.
        assert_eq!(paths(&cfg(&top.join("sub"), true, &[])), set(&[".gitignore", "b", "deep/c"]));
        assert_eq!(paths(&cfg(&top.join("sub/deep"), true, &[])), set(&["c"]));
        assert_eq!(walker_files(&opts(&top.join("sub"), true, true, &[]), None), set(&[".gitignore", "b", "deep/c"]));
        // A linked worktree and a submodule are repositories too.
        git(&top, &["add", "-A"]);
        git(&top, &["-c", "user.name=n", "-c", "user.email=e", "commit", "-qm", "one"]);
        git(&top, &["worktree", "add", "-q", "--detach", "../w"]);
        let linked = t.path().join("home/w");
        assert_eq!(paths(&cfg(&linked, true, &[])), &paths(&c) | &set(&[".git"]));
        // A repository inside the tree has rules of its own.
        git(&top, &["init", "-q", "sub/repo"]);
        write(&top, "sub/repo/.gitignore", "*.inner\n");
        for file in ["x.zz", "x.own", "x.inner", "deep/x.zz"] {
            write(&top.join("sub/repo"), file, "");
        }
        let nested = ["sub/repo/.gitignore", "sub/repo/x.zz", "sub/repo/x.own", "sub/repo/deep/x.zz"];
        assert_eq!(paths(&c), &set(&["a", ".gitignore", "sub/.gitignore", "sub/b", "sub/deep/c"]) | &set(&nested));
        write(&top, ".gitignore", "repo/\n");
        assert!(!paths(&c).iter().any(|p| p.starts_with("sub/repo")));
    }

    #[test]
    fn ignore_files_for_a_directory_they_hide() {
        use IgnoreFiles::{All, FromAbove};
        let of = |rules: &str, own_rules: &str, repository: bool| {
            let t = TempDir::new().unwrap();
            let top = t.path().join("p");
            for file in ["dist/a.zz", "dist/js/b.yy", "src/c"] {
                write(&top, file, "");
            }
            write(t.path(), ".gitignore", if repository { "*\n" } else { "" });
            write(&top, ".gitignore", rules);
            if !own_rules.is_empty() {
                write(&top, "dist/.gitignore", own_rules);
            }
            if repository {
                git(&top, &["init", "-q"]);
            }
            for dir in [top.clone(), top.join("src")] {
                assert_eq!(ignore_files_for(&dir, true), All, "{rules:?} {own_rules:?}");
                assert_eq!(ignore_files_for(&dir, false), All, "{rules:?} {own_rules:?}");
            }
            (ignore_files_for(&top.join("dist"), true), ignore_files_for(&top.join("dist"), false))
        };
        for repository in [true, false] {
            for rules in ["dist/\n", "dist\n", "/dist/*\n", "dist/**\n", "dist/*\n!dist/not-there\n"] {
                assert_eq!(of(rules, "", repository), (FromAbove(0), FromAbove(0)), "{rules:?}");
                assert_eq!(of(rules, "*.yy\n", repository), (FromAbove(0), FromAbove(0)), "{rules:?}");
                for own in ["*\n", "*\n!.gitignore\n", "*\n!js/\n!js/b.yy\n!not-there\n"] {
                    let want = if own.contains("js") { FromAbove(0) } else { IgnoreFiles::None };
                    let got = of(rules, own, repository);
                    // An exception for something that is there brings it back where the directory is not excluded.
                    let kept = own.contains("js") && !["dist/\n", "dist\n"].contains(&rules);
                    assert_eq!(got, if kept { (All, All) } else { (want, want) }, "{rules:?} {own:?}");
                }
            }
            assert_eq!(of("", "*\n", repository), (IgnoreFiles::None, All));
            assert_eq!(of("", "*\n!.gitignore\n", repository), (IgnoreFiles::None, All));
            for rules in ["", "*.zz\n*.yy\n", "/js/\n", "*\n!dist/\n!src/\n!js/\n!*.yy\n!c\n!.gitignore\n"] {
                assert_eq!(of(rules, "", repository), (All, All), "{rules:?}");
            }
        }
        // Something is kept.
        let t = TempDir::new().unwrap();
        write(t.path(), "dist/.gitkeep", "");
        write(t.path(), "dist/a", "");
        write(t.path(), ".gitignore", "dist/*\n!dist/.gitkeep\n");
        assert_eq!(ignore_files_for(&t.path().join("dist"), true), All);
        // Everything from the topmost ignored directory down to the chosen one counts.
        for (outer, own, want) in [
            ("out/\n", "*.log\n", FromAbove(2)),
            ("out/*\n", "*.log\n", FromAbove(2)),
            ("proj/\n", "*.log\n", FromAbove(1)),
            ("sub/\n", "*.log\n", FromAbove(0)),
            // The rest hides it too, but not what is from there downwards.
            ("out/\n", "sub/\n", FromAbove(0)),
            ("out/\n", "/sub/*\n", FromAbove(0)),
            ("out/\n", "*\n", FromAbove(0)),
            // The project is not ignored here.
            ("", "sub/\n", FromAbove(0)),
            ("", "*.log\n", All),
        ] {
            let t = TempDir::new().unwrap();
            write(t.path(), "out/proj/sub/a", "");
            write(t.path(), "out/proj/.gitignore", own);
            write(t.path(), ".gitignore", outer);
            git(t.path(), &["init", "-q"]);
            for named in [true, false] {
                assert_eq!(ignore_files_for(&t.path().join("out/proj/sub"), named), want, "{outer:?} {own:?}");
            }
        }
        // One ignored directory in another, and so on: the first rules that leave something apply.
        let t = TempDir::new().unwrap();
        write(t.path(), "out/proj/target/debug/deps/a", "");
        write(t.path(), ".gitignore", "out/\n");
        write(t.path(), "out/proj/.gitignore", "target/\n");
        git(t.path(), &["init", "-q"]);
        let of = |dir: &str| {
            let dir = t.path().join("out/proj/target").join(dir);
            assert_eq!(ignore_files_for(&dir, true), ignore_files_for(&dir, false));
            ignore_files_for(&dir, true)
        };
        assert_eq!((of(""), of("debug/deps")), (FromAbove(0), FromAbove(2)));
        write(t.path(), "out/proj/target/.gitignore", "*.log\n/debug/deps/\n");
        assert_eq!((of(""), of("debug"), of("debug/deps")), (FromAbove(0), FromAbove(1), FromAbove(0)));
        write(t.path(), "out/proj/target/debug/deps/.gitignore", "*\n");
        assert_eq!(of("debug/deps"), IgnoreFiles::None);
        // Its own rules hide all of `target` only together with those above it.
        write(t.path(), "out/proj/.gitignore", "target/*\n!target/debug/\n");
        write(t.path(), "out/proj/target/.gitignore", "debug/\n");
        assert_eq!((of(""), of("debug")), (FromAbove(0), FromAbove(0)));
        // A repository in an ignored directory has rules of its own.
        let t = TempDir::new().unwrap();
        write(t.path(), "vendor/r/a", "");
        write(t.path(), ".gitignore", "vendor/\n");
        assert_eq!(ignore_files_for(&t.path().join("vendor/r"), false), FromAbove(1));
        git(&t.path().join("vendor/r"), &["init", "-q"]);
        assert_eq!(ignore_files_for(&t.path().join("vendor/r"), false), All);
        assert_eq!(ignore_files_for(&t.path().join("missing"), true), All);
    }

    /// Repeatable random choices.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }

        fn of<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }

        fn ignore_file(&mut self) -> String {
            let mut text = String::new();
            for _ in 0..1 + self.below(4) {
                let negated = if self.below(4) == 0 { "!" } else { "" };
                let name = self.of(&["a", "b", "c", "d", "*.x", "*.y", "a.x", "?", "*", "[ab]", "b*"]);
                let line = match self.below(9) {
                    0 => format!("/{name}"),
                    1 => format!("{name}/"),
                    2 => format!("{}/{name}", self.of(&["a", "b", "c", "*"])),
                    3 => format!("{}/**", self.of(&["a", "b", "c"])),
                    4 => format!("**/{name}"),
                    5 => format!("{}/*", self.of(&["a", "b", "c"])),
                    _ => name.to_string(),
                };
                text += &format!("{negated}{line}\n");
            }
            text
        }

        /// Fills `dir` with files, directories and files called one of `ignore_files`.
        fn tree(&mut self, dir: &Path, depth: usize, ignore_files: &[&str]) {
            std::fs::create_dir_all(dir).unwrap();
            for name in ["a", "b", "c", "d"] {
                match self.below(4) {
                    0 => write(dir, name, ""),
                    1 | 2 if depth > 0 => self.tree(&dir.join(name), depth - 1, ignore_files),
                    _ => {}
                }
            }
            for name in ["a.x", "b.x", "a.y", "e"] {
                if self.below(2) == 0 {
                    write(dir, name, "");
                }
            }
            for file in ignore_files {
                if self.below(3) == 0 {
                    write(dir, file, &self.ignore_file());
                }
            }
        }

        fn dir_in(&mut self, dir: &Path) -> Option<PathBuf> {
            let dirs = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
            let mut dirs: Vec<PathBuf> = dirs.filter(|p| p.is_dir() && !p.ends_with(".git")).collect();
            dirs.sort();
            let n = dirs.len();
            (n > 0).then(|| dirs.swap_remove(self.below(n)))
        }
    }

    /// How many random trees a test tries.
    fn rounds() -> u64 {
        std::env::var("QUARRY_RANDOM_TREES").ok().and_then(|n| n.parse().ok()).unwrap_or(30)
    }

    fn all_files(root: &Path) -> Vec<String> {
        let mut c = cfg(root, true, &[]);
        c.ignore_files = IgnoreFiles::None;
        paths(&c).into_iter().collect()
    }

    /// The walk, [`IgnoreRules`] and the grep's walk find `want` below `root`.
    fn assert_files(root: &Path, want: &BTreeSet<String>, what: &str) {
        let c = cfg(root, true, &[]);
        assert_eq!(&paths(&c), want, "{what}");
        assert_eq!(&walker_files(&opts(root, true, true, &[]), None), want, "{what}");
        let files = all_files(root);
        assert_rules_agree(&c, &files.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// In a repository the files are those git lists, for the top level, directories below it, and repositories
    /// inside, whatever ignore files there are above it.
    #[test]
    fn random_repositories_list_the_files_git_does() {
        for seed in 1..=rounds() {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let t = TempDir::new().unwrap();
            for name in [".gitignore", ".ignore"] {
                write(t.path(), name, &random.ignore_file());
                write(t.path(), &format!("up/{name}"), &random.ignore_file());
            }
            let top = t.path().join("up/a");
            random.tree(&top, 3, &[".gitignore"]);
            git(&top, &["init", "-q"]);
            write(&top, ".git/info/exclude", &random.ignore_file());
            if let Some(nested) = random.dir_in(&top).and_then(|dir| random.dir_in(&dir)) {
                git(&nested, &["init", "-q"]);
            }
            let want = git_files(&top);
            assert_files(&top, &want, &format!("seed {seed}"));
            // A root below the top level, unless git ignores that directory.
            if let Some(dir) = random.dir_in(&top) {
                let prefix = format!("{}/", dir.file_name().unwrap().to_str().unwrap());
                let below: BTreeSet<String> =
                    want.iter().filter_map(|f| f.strip_prefix(&prefix)).map(String::from).collect();
                if !below.is_empty() {
                    assert_files(&dir, &below, &format!("seed {seed}, below {prefix}"));
                }
            }
        }
    }

    /// What a walk of `dir` finds with the ignore files chosen for it; grep's walk finds the same.
    fn chosen(dir: &Path, named: bool, what: &str) -> BTreeSet<String> {
        let ignore_files = ignore_files_for(dir, named);
        let c = WalkConfig { ignore_files, ..cfg(dir, true, &[]) };
        let files = paths(&c);
        let options = WalkOptions { ignore_files, ..opts(dir, true, true, &[]) };
        assert_eq!(walker_files(&options, None), files, "{what}");
        let all = all_files(dir);
        assert_rules_agree(&c, &all.iter().map(String::as_str).collect::<Vec<_>>());
        files
    }

    fn dirs_below(dir: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            if entry.is_dir() && !entry.ends_with(".git") {
                dirs.extend(dirs_below(&entry));
                dirs.push(entry);
            }
        }
        dirs.sort();
        dirs
    }

    /// Those of `files` that are below `dir`, relative to it.
    fn files_below(files: &BTreeSet<String>, root: &Path, dir: &Path) -> BTreeSet<String> {
        let prefix = format!("{}/", rel_string(root, dir).unwrap());
        files.iter().filter_map(|f| f.strip_prefix(&prefix)).map(String::from).collect()
    }

    /// Whether the ignore files exclude the directory itself or one above it.
    fn git_ignores(top: &Path, dir: &Path) -> bool {
        let mut git = std::process::Command::new("git");
        git.args(["check-ignore", "-q"]).arg(dir).current_dir(top);
        git.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
        git.status().unwrap().success()
    }

    /// The files git lists in `dir` as a repository of its own.
    fn git_files_alone(dir: &Path) -> BTreeSet<String> {
        git(dir, &["init", "-q"]);
        let files = git_files(dir);
        std::fs::remove_dir_all(dir.join(".git")).unwrap();
        files
    }

    /// A directory is listed and searched as the index of any directory above it shows it, when that has files
    /// there (but for an index without rules, whose root has a `*` of its own); and in an ignored directory as if
    /// this were a repository, as long as that leaves something. The same for ignored directories in it.
    #[test]
    fn random_directories_in_an_ignored_one_agree() {
        let mut nested = 0;
        // Each tree is walked from all its directories.
        for seed in 1..=rounds().div_ceil(3) {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let t = TempDir::new().unwrap();
            let build = t.path().join("build");
            random.tree(&build, 3, &[".gitignore"]);
            let outer = random.of(&["build/\n", "build\n", "/build/*\n", "build/**\n", "*\n"]);
            write(t.path(), ".gitignore", &(random.ignore_file() + outer));
            git(t.path(), &["init", "-q"]);
            for dir in dirs_below(&build) {
                if random.below(4) == 0 {
                    let rules = std::fs::read_to_string(dir.parent().unwrap().join(".gitignore")).unwrap_or_default();
                    let name = dir.file_name().unwrap().to_str().unwrap();
                    write(dir.parent().unwrap(), ".gitignore", &format!("{rules}/{name}/\n"));
                }
            }
            git(&build, &["init", "-q"]);
            let want = git_files(&build);
            let dirs = dirs_below(t.path());
            let is_ignored = |dir: &Path| dir != build && git_ignores(&build, dir);
            let outermost: Vec<&PathBuf> =
                dirs.iter().filter(|d| is_ignored(d) && !is_ignored(d.parent().unwrap())).collect();
            std::fs::remove_dir_all(build.join(".git")).unwrap();
            let what = |dir: &Path| format!("seed {seed}, {}", dir.display());
            let listed: Vec<BTreeSet<String>> = dirs.iter().map(|dir| chosen(dir, true, &what(dir))).collect();
            for (dir, files) in dirs.iter().zip(&listed).filter(|(dir, _)| **dir != build) {
                let below = files_below(&want, &build, dir);
                assert!(below.is_empty() || *files == below, "{}: {files:?}, want {below:?}", what(dir));
            }
            for dir in outermost {
                let own = git_files_alone(dir);
                nested += usize::from(!own.is_empty());
                let files = &listed[dirs.binary_search(dir).unwrap()];
                assert!(own.is_empty() || *files == own, "{}: {files:?}, own {own:?}", what(dir));
            }
            for dir in dirs.iter().filter(|dir| ignore_files_for(dir, false) != IgnoreFiles::None) {
                let index = chosen(dir, false, &what(dir));
                for (sub, files) in dirs.iter().zip(&listed).filter(|(sub, _)| *sub != dir && sub.starts_with(dir)) {
                    let below = files_below(&index, dir, sub);
                    let what = || format!("{}, index of {}", what(sub), dir.display());
                    assert!(below.is_empty() || *files == below, "{}: {files:?}, want {below:?}", what());
                }
            }
        }
        assert!(nested > 0);
    }

    /// Without a repository every ignore file above the root applies, as in the `ignore` crate.
    #[test]
    fn random_trees_list_the_files_the_ignore_crate_does() {
        for seed in 1..=rounds() {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let t = TempDir::new().unwrap();
            let root = t.path().join("up/a");
            random.tree(&root, 3, &[".gitignore", ".ignore", ".git/info/exclude"]);
            for dir in ["", "up/"] {
                for name in [".gitignore", ".ignore"] {
                    if random.below(2) == 0 {
                        write(t.path(), &format!("{dir}{name}"), &random.ignore_file());
                    }
                }
            }
            let mut want = BTreeSet::new();
            let mut walk = WalkBuilder::new(&root);
            walk.hidden(false).require_git(false).filter_entry(|e| e.file_name() != ".git");
            for entry in walk.build().map(Result::unwrap).filter(is_file_entry) {
                want.insert(rel_string(&root, entry.path()).unwrap());
            }
            assert_files(&root, &want, &format!("seed {seed}"));
        }
    }
}
