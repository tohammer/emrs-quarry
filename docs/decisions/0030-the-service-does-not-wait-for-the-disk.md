# 0030 — The service does not wait for the disk; a walk's task does

Date: 2026-12-29
Status: accepted; amends ADR 0028; amended by ADRs 0031 (targets of
links) and 0032 (git directories elsewhere)

## Context

A file system can stop answering, such as a network one whose server is
gone. ADR 0028 moved the look at the root to a thread of its own for that
reason, but other work still ran on the instance's thread: checking,
canonicalizing and watching the root at the start and after it was
replaced, and looking for the ignore files at the beginning of every walk.
Adding a watch was no better on another thread: notify waits for its own
thread to add it, and whoever adds one holds the locks on the watcher's
state, which the service took when a walk began and when it stopped. A
finished index could not answer then, and the instance could not be
stopped.

Options:

- **A time limit around each step,** as for the look at the root. Every
  step needs a rule for its late answer, and every request pays the wait.
- **A thread that owns the `notify` watcher** and takes commands. Keeps the
  locks away from the service, but the walk must wait for its answers, since
  a directory is watched before it is listed; and the ignore files need
  another thread.
- **A watcher of its own for every root,** so that the walk of a new root
  need not wait for one that hangs. Leaves a hanging thread behind for every
  root that was replaced.
- **The walk's task does all of it.** The steps have one order anyway: watch
  the root, choose the ignore files, begin, list.

## Decision

The last. The instance's thread owns the index, the requests and the choice
what happens next; it makes no file-system call, adds and removes no watch
and takes no lock that is held during one.

- `start` creates the `notify` backend and the threads, which does not touch
  the project's disk. The task of the first walk of a root watches it, that
  of every walk looks for the ignore files, and then reports `WalkBegun`.
- For a replaced root the service only counts up the number of the backend.
  From then on nothing that comes from the old root counts, and the task of
  the next walk replaces the backend.
- Until the first walk of a root begins, the root is *pending*:
  `:watching` is nil, requests do not compare it with what is at the path,
  and the watcher thread drops events. The walk sees what they report. A
  change translated earlier could remove a path from the index that was
  created before the root was watched, for which no other event comes.
  Dropped events about ignore files or a `.git` start another walk, which
  adds the watches again: the first one may have chosen its ignore files, and
  `.git/info` been watched, before the change.
- An instance has one walk task at a time. The walk of a new root waits for
  the end of an abandoned one. The end is reported when the task's report is
  dropped, so also after a panic. When the first walk of a root ends that way
  before it begins, the root would stay pending. The service then drops the
  watcher and emits `(:watch-failed)`, and `quarry-find-file` rescans before
  each prompt, as after any failure to watch. A walk that fails later, or
  that was abandoned, does not end the watching.
- Stopping sets flags and sends a message; the watcher thread drops the
  backend.
- `start` still fails for a root that is missing or no directory. A task
  looks at it, and `start` waits for one second. After that the instance
  starts without the answer, and a missing root is one that was removed
  (ADR 0028).

## Consequences

- While the disk hangs, queries, `(:status)`, cancelling and stopping work,
  and one walk task, one look at the root and the watcher's threads hang,
  however many requests come. They go on when the disk answers.
- A walk that hangs is a slow walk to Emacs: `:indexing` is t, `(:rescan)`
  waits, and so does `(:files)`, by its own rule; `project-files` falls back
  after `quarry-files-timeout`.
- The index does not follow changes while a watch that is being added hangs,
  also of directories that answer; the events are handled afterwards.
- A replaced root whose old walk hangs is walked only after that has
  answered, even if the new one is on another disk; `quarry-stop` helps.
- Every start of an instance on a disk that hangs leaves its threads behind
  until the disk answers.
- After `quarry-stop` the inotify instance is closed by the watcher thread,
  a moment later than before.
- The first request after a start is answered up to one second late when the
  disk hangs. The 200 ms of ADR 0028 stay as they are.
