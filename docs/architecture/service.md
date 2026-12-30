# Architecture: the service

The Rust side: threads, messages, rescans, queries and watching. Part of
[the architecture](../architecture.md).

## Threads

| Thread | Runs | Talks to the service by |
|---|---|---|
| emrs worker pool | `IndexService::handle`, one message at a time per instance | owns the index |
| walk task (`ctx.spawn`), one at a time per instance | Watches a new root, looks for the ignore files to use, then `walk::walk_dirs`, which uses the `ignore` crate's parallel walker with one thread per core | `WalkBegun`, `WalkBatch`, `WalkDone` self-messages |
| root check (`ctx.spawn`) | Looks at the root when the instance starts | channel; `start` waits for 1 s at most |
| `:files` stream task (`ctx.spawn`) | Sends a snapshot of the index to the stream (capacity 4096), stops when the stream's token is cancelled | stream |
| `notify` backend thread, debouncer thread (100 ms window) | Collect and debounce file-system events | channel to `quarry-watch` |
| `quarry-root` | Looks at the root's path (one `stat`) when a request asks for it | channels |
| `quarry-links` | Looks at the targets of symbolic links that lead out of the watched directories, one after another | channel; its findings to `quarry-watch`, the end of a look to the request that waits |
| `quarry-git` | Follows the `.git` files of linked worktrees and submodules, watches the `info` directories they lead to with a `notify` backend of its own, and looks again at `.git`s that are not complete | channel; tells `quarry-watch` that other rules apply |
| `quarry-watch` | Translates debounced events into changes, walking new directories itself | `FsChanges`, `FsRescan`, `RootLost`, `WatchFailed` self-messages |
| scoring threads (`std::thread::scope`) | Score chunks of the index when more than 10,000 paths are to be scored | joined before the query returns |

The thread that runs `IndexService::handle` never waits for the disk: it
makes no file-system call, adds and removes no watch, and takes none of the
locks that are held during one (the directory state, the `notify` backend,
the gate for its events). So a finished index answers, and the instance
stops, while a file system hangs, and the threads that hang do not become
more with each request (ADR 0030). Two short waits are left: for the root
check at the start, and in a request for the looks at the root and at
targets of links, together (see "Watching").
`Watcher` in `src/watch.rs` is the handle for this thread; what needs the
disk is in `Preparation`, for the walk task, and on the other threads above.

Two kinds of tests check this. Those named `hang_of_…` stop a thread at a
chosen point through a hook, on macOS too. Those named `hanging_disk_…`
(Linux) have the link targets, the git directory or the project on a FUSE file
system that stops answering (`src/hanging_disk.rs`), so they also find a look at
the disk that nobody thought of. A process of its own serves that file system:
Linux cannot end a process while one of its threads waits for such an answer.

## Message flow

Requests from Emacs: `:query`, `:files` (stream), `:rescan`, `:status`.
Internal requests, `#[serde(skip_deserializing)]` so Emacs cannot send
them: `WalkBegun`, `WalkBatch`, `WalkDone`, `FsChanges`, `FsRescan`, `RootLost`,
`AnswerLate`, `WatchFailed`.
Events to Emacs: `:indexed`, `:changed`, `:watch-failed`. The exact shapes
are in the module docs of `src/service.rs`.

`start` validates the root, creates the watcher (a failure only disables
watching; with the start argument `:watch nil` there is none, see
"Watching"), and spawns the first walk, which watches the root, without
waiting for it. When the check of the root takes longer than a second, the
instance starts without it; a root that turns out to be missing is then
treated as one that was removed.

## Generations and rescans

Every walk has a generation number and builds a fresh index from its
batches. Until the walk's `WalkDone`, queries use the previous index (or,
during the first walk, the partial fresh one); batches and `WalkDone` of
any other generation are discarded. File-system changes during a walk are
applied to the index queries use and recorded; at `WalkDone` they are
replayed on the fresh index before it becomes current, so no change is
lost.

Rescans coalesce: a `:rescan` or watcher `FsRescan` while a walk runs only
sets "walk again", and one follow-up walk starts when the running walk
ends. Only `stop()` and a replaced root (see "Watching") cancel a walk; the
walk of the new root starts when the task of the cancelled one has ended,
which is at once unless the disk hangs. `:rescan` replies are answered by the
first walk that started after the request; `:files` streams wait only for
the running walk. A walk that fails keeps the old index (or makes the
partial one current when there was none); the `:rescan` calls waiting for
it fail with the message. The exact rules are in the spec, section
"Rescans".

## Queries, narrowing and scoring

Emacs cancels the query of an earlier input; one that is cancelled while
it waits for its turn is not scored.

A query parses the text with nucleo's `Pattern` (smart case, smart
normalization) and ranks by score descending, then path length, then path.
In the substring style (`:substring t`, ADR 0004) `matcher::parse` builds
the pattern atom by atom and turns plain fuzzy atoms into substring atoms;
a leading `'` marks a fuzzy one. Match positions are computed only for the
returned paths, atom by atom, so each position carries its term number
(`:groups`).

`:dir` (ADR 0020) limits a query to the paths below a directory. The
service normalizes it (nil and `""` mean the whole index; a missing
trailing `/` is added; a `D` that starts with `/` or has an empty, `.` or
`..` component is the error `invalid :dir`). A candidate is an index path
that starts with `D` plus a `/`, so only whole components count: `src/`
does not take `srcx/a`. Each candidate is matched on the part after `D`: its
`Utf32String` haystack is sliced after the number of characters of `D`, so
the directory's own characters neither match nor rank. Scores, positions
and `:groups` refer to that part, and `:paths` are relative to `D`.
`:total` counts the matches below `D` only; a `D` with nothing below it is
`:total 0`, not an error. The ranking is the same (score, then path
length, then path): with a common prefix the full paths order as the parts
do. The filter runs inside the scoring, so the 10,000-path threshold for
scoring in parallel counts the candidates before the filter.

The matcher remembers the last query, the index version and the full set of
matching paths, the style and the directory. The next query of the same
style and directory scores only that set when the index is unchanged and the new text extends the old text
in a way that cannot match more (`matcher::narrows`: no `!` or `$`
involved, the old text does not end in `\` or `$`, not both the last
atom and the appended text are non-ASCII, and not a backslash in the last
atom with non-ASCII appended text). Otherwise it scores the whole index. When more than 10,000 paths are
scored, the set is split into one
chunk per core, each chunk is scored on a scoped thread with its own
matcher, and the per-chunk top results are merged. Both optimisations
return exactly what single-threaded scoring of the whole index returns; a
Rust test checks it.

## Watching

With the start argument `:watch nil` no `Watcher` is created: `(:status)`
reports `:watching nil`, no `(:watch-failed)` event is emitted, and the
walks report their directories to nobody. Such a root is a directory that
somebody named, so its own ignore files do not apply when they hide all of
it. When files above the root hide it, only those from the topmost ignored
directory downwards apply, and so on while these hide it too, at last only
its own, then none, with and without a watcher
(`walk::ignore_files_for`, asked when a full walk starts; the
watcher keeps the answer until the next one). Everything else is as with a
watcher: walks, generations, `(:rescan)`, queries. The index then changes
only by walks. The Elisp side starts a one-shot instance this way
([elisp.md](elisp.md), "Targets and one-shot records").

The watcher covers exactly the directories the walk visits. On Linux that
is one non-recursive inotify watch per directory, plus `<dir>/.git/info`
where it exists. Elsewhere the root is watched recursively and events are
filtered (`Mode::Recursive`; CI runs the Rust tests and the ERT suite on
macOS, nothing runs on Windows). In both cases the `info` directories that
`.git` files lead to are watched as well (below).

The watcher keeps a set of known directories, each stamped with a clock
value. A full walk advances the clock and confirms every directory it
visits; when its index becomes current, directories with an older stamp are
dropped with their watches. This reconciles the watch set with the walk
without a second tree traversal.

Events are translated by comparing each affected path with the disk, which
makes paired and unpaired rename halves behave the same: a file that exists
and is not ignored is added, a missing path is removed (a missing known
directory removes everything below it), a new directory is walked and its
directories watched, and the entry of a file it replaced is removed. `notify-debouncer-full` drops a create and remove
within its window, so raw remove and rename-away events also go straight
to the translating thread. A changed ignore file in a non-ignored
directory, a `.git` that appears or goes (ignore files apply from the top
level of a repository downwards, ADR 0029), a `.git` file that is edited, or
lost events produce a full rescan instead.

An ignore file or a `.git` that is there for less than the debouncer's window
can be read by a walk all the same, and its removal is then told by the raw
event only. Such a removal in a known directory starts a full rescan half a
second later, unless something else has started one since: of a file that was
there for longer the debouncer tells too, so removing or saving it is one walk.
What remains is one walk for every ignore file or `.git` that comes and goes at
once, also when nobody has read it.

What makes a `.git` a repository can come after the rescan: `git init` on
a busy disk, a copy, an archive being unpacked, or the git directory that
the `.git` file of a worktree or submodule names. A directory whose
`.git` has no `HEAD` or no `info` directory is therefore looked at again,
at first every 100 ms, then after a quarter of the time that has passed,
at least every 30 seconds, and a change starts a rescan. This is a timer
and not a watch, because the git directory can be anywhere and need not
exist yet. A repository that never gets an `info` directory costs a few
`stat` calls every 30 seconds. `quarry-git` does this, because the disk of the
git directory can hang.

The `info/exclude` that a `.git` file leads to can be anywhere: that of a
linked worktree is in the main repository, that of a submodule in
`.git/modules` of the repository around it. `quarry-git` watches its `info`
directory, not recursively, and nothing else of the git directory (ADR 0032):

- Whoever reads the rules of a known directory with a `.git` file records what
  the file led to: the `info` directory and the content of its `exclude`, of
  which the rules are made. The record lives as long as the directory is known
  and full walks find the file.
- After a walk, or a change of the records or of the known directories,
  `quarry-git` brings its watches in line: each `info` that a record names
  once, by device and inode number, however many `.git` files lead to it.
  One that the project's own watches cover (the `.git/info` of a main checkout
  in the project, a directory that is indexed, everything below the root in
  recursive mode) gets no second watch; its events come through `quarry-watch`.
  When that ends, `quarry-git` watches it.
- When a watch was added or removed, or the project's watches cover others than
  before, the content of each `exclude` is compared with the recorded one. So a
  change between the walk and the watch is not missed, nor one while FSEvents
  starts again on macOS, which it does for every watch that is added or removed.
  The same when a record is new or has another content than before: a walk can
  record late what it read before the watch of another record was added. Not
  while an edit is known, since a walk follows from that anyway.
- A watch belongs to a directory and its path: when the repository is renamed
  and the `.git` file repaired, the `info` is watched anew at its new path.
- An event at the `exclude` starts a rescan 100 ms later. An `info` that goes
  does too; the walk then finds the `.git` incomplete, which is looked at
  again as above.
- The backend is there only while there is something to watch, so other
  projects need no second inotify instance. Its thread hangs when it adds a
  watch on a disk that does not answer; that of the project's backend does not.
- `quarry-watch` does not follow a `.git` file that is on record. Until a walk
  has read the new `exclude` it goes by the old one, or by what it read itself
  when it met the file first; when the walk finds something else, another walk
  follows. The same when two threads of a walk find different content.

What is left: `quarry-watch` follows a `.git` file that it meets for the first
time, such as one in a directory moved into the project, and one above the
root, and does not handle events while the disk there hangs. While
`quarry-git` hangs with one git directory, it notices nothing about the others
either, whatever disk they are on: no edit of their `exclude`, and no `.git`
that becomes complete. It catches up when the disk answers. A full walk reads
every `exclude`, and hangs with it (a slow walk, ADR 0030). A git
directory that is not below a watched one and is replaced by renaming it, or a
directory above it, makes no event; the next full walk notices.

A symbolic link to a file is an entry, but a change of its target makes no
event at the link. The watcher keeps the set of links and looks at them
100 ms after any change or full walk. After a look it rests 20 times as long as
the look took, so that a tree with many links costs at most a twentieth
of a core while files keep changing.

A target that is not watched (outside the root, in an ignored directory,
or behind a linked one) makes no event at all, and its disk can be another
one, which can hang. Such links "lead outside". At every look the
watcher finds out anew which do, by reading each link itself and going on
through known directories only. It never follows a link blindly: the link can
have been replaced, and the event of that not have come yet. Those that lead
outside are left to `quarry-links` (ADR 0031):

- It looks at these links after a change too, and when a request from Emacs
  asks for it, but for requests at most every 500 ms and with the same rest.
  A request in between makes a look due at the end of that time. A new link
  is looked at at once. Without a link that leads outside a request asks for
  nothing.
- The request waits for the end of the look, sharing the 200 ms with the look
  at the root. It does not wait when the last look took more than 20 ms or
  the last answer more than 200 ms, nor for the first look after a walk,
  which has just looked at the targets itself.
- The thread only looks. `quarry-watch` turns its findings into changes, by
  the same rules as others (ignore rules, number of the backend, nothing
  while the root is pending), and drops those about a link that an event or
  a walk met again meanwhile. So all changes to the index have one order.
- The changes are messages behind the request in the mailbox. The request is
  therefore put behind them (`AnswerLate`), and so are those that came after
  it, each with a message of its own.
- While a target hangs, `quarry-links` hangs, and links that lead outside are
  not followed, on whatever disk. What it found before that is used at the
  next request. Links that took more than 200 ms are looked at last the next
  time. Events, and links that stay inside, are handled as usual. A full walk
  looks at all targets itself and hangs with them (ADR 0030).

A known directory can have lost its watch without the watcher knowing:
the directory was replaced, and the events were lost, or dropped with
the batch of an ignore-file change (a `git checkout` does both at once).
After lost events, after a batch that reported a directory and was
dropped, and for `(:rescan)`, full walks therefore re-add every directory
watch, until a walk that began after that has become current. Other
rescans do not, because it makes them two to three times slower (20,000
directories: 3.1 s instead of 1.1 s on a busy laptop, 2026-12-26).
inotify has one watch per directory, not per path, so the watcher also
remembers each directory's device and inode number: when it drops the old
path of a renamed directory that a walk has already watched under the new
path, it watches the new one again.

The root's path can lead to another directory than before: the project
was deleted and cloned again, or renamed and created anew. The watcher
reports the removal or renaming of the root itself (`RootLost`); of a
directory renamed above it there is no event, so every request from Emacs
also compares the directory at the path with the watched one, at the cost
of one `stat`. When they differ the service starts over: the index is
emptied, a running walk is abandoned, and a new walk answers the waiting
replies; before it lists anything, its task has a new `notify` backend watch
the new root. Until then, as before the first walk of an instance, the root
is pending: `:watching` is nil, requests do not look at the path, and events
are dropped, because the walk will see what they report (after one about an
ignore file, a `.git` or the root itself, another walk follows). While there is no
directory at the path, nothing is watched and `:watching` is nil. The `stat` is
made by a thread of its own, one at a time, because it hangs when the
file system does not answer (a network one whose server is gone). A
request waits for it for 200 ms at most, and not at all after one was
slower than that, until one was fast again; a late answer is used by the
next request. Only "no such directory" or another identity counts: other
errors, such as those of a lost server or of a directory above that
cannot be searched, leave the index as it is. The
backends are numbered, and events and changes that come from an earlier
one are dropped (ADRs 0028, 0030).

On macOS an event that tells that the root is gone need not be news: FSEvents
also reports what happened up to about 10 ms before the watch (measured on a
quiet Mac, 2026-12-30), such as the removal of the root before this one. With
a recursive watch `quarry-watch` therefore looks at the path first. When it
certainly leads to the watched directory by the same real path (device, inode
number, creation time and canonical path are as they were), the index stays
and a full rescan follows, because changes made while the root was renamed
away make no event. Otherwise it reports `RootLost` as above. That includes a
file system without creation times, where it is not certain, and the same
directory under another real path (the root is a link, or only the case of
its name changed): FSEvents goes by the real path, so the old watch would
report nothing more. When the look hangs, `quarry-watch` hangs with it, as at
any other path, and the service goes on answering from its index. Such late
events about an ignore file or a `.git` cost one more walk, nothing else.

When the inotify limit is reached, the backend fails, or the first walk of a
root fails before it has the root watched (a panic, or no thread for it),
the watcher is dropped and `WatchFailed` is sent once; the instance keeps
answering from the index it has, and `quarry-find-file` sends `:rescan`
before each prompt.
