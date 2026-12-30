# 0032 — The exclude files that `.git` files lead to have a watcher of their own

Date: 2026-12-29
Status: accepted; amends ADRs 0029 and 0030

## Context

In a linked worktree or a submodule `.git` is a file, and the `info/exclude`
that applies is in a git directory elsewhere: outside the project, in
`.git/modules`, or in another checkout in the project. A change to it took
effect only with the next full walk.

Its `info` directory has to be watched, but it can be on another disk, which
can hang (ADR 0030), several `.git` files can lead to the same one, and the
project's own watches can cover it. inotify has one watch per directory in an
instance, whatever the path, and `notify` keeps them by path: when one of two
paths is given up, the watch of the other ends.

Options:

- **The project's backend watches it too.** One inotify instance. But the
  thread of a backend adds the watches and reads the events, so a watch on a
  disk that hangs ends the events of the whole project, whoever asks for it.
  On macOS each added watch restarts the stream of the project, and events
  in between can be lost.
- **Look at the file from time to time,** or at every request as for the root.
  No watch, but a `stat` per `.git` file each time, and a change shows late.
- **A backend of its own,** used by a thread of its own.

## Decision

The last.

- The thread `quarry-git` follows the `.git` files that walks and the watcher
  met, and watches their `info` directories: each once, by device and inode
  number, at the path that it has now, and not those that the project's
  watches cover. The backend exists only while it watches something.
- Watches are added after the walk has read the files, so that no walk waits
  for them. The rules keep the text they were made of, and after a change of
  the watches or of these texts they are compared with the files: a walk can
  record late what it read before the watch was there. Not after every walk,
  which would read each file twice.
- The watcher thread takes the rules of a known `.git` file from the last walk
  instead of following it. A walk that finds others, after the watcher
  thread used the old ones, is followed by another walk. So is one during which
  the same `.git` file led to different texts, whoever read them: only one is
  on record, and the index is made of both.
- `quarry-git` also looks at the `.git`s that are not complete yet, which the
  watcher thread did.
- An `info` that cannot be watched is left alone until the next walk. The
  limit of watches, or no inotify instance for the second backend, ends the
  watching of the project with a message, as for any directory: Emacs then
  rescans before each prompt, so the rules are right.

## Consequences

- An edit of such an `exclude` applies like one of `.git/info/exclude`, without
  `quarry-rescan`.
- A project with a linked worktree or a submodule whose `info` is not covered
  uses a second inotify instance (the usual limit is 128 per user). Every
  watched project has one more thread, which waits.
- While the disk of a git directory hangs, events of the project are handled,
  requests are answered and the instance stops. A `.git` file that the
  watcher thread meets for the first time, or one above the root, still holds
  up the events, because the rules are needed to go on. A full walk hangs as
  before.
- One thread serves all git directories. While it hangs with one, edits of the
  other `exclude` files that it watches are not noticed, and neither are
  incomplete `.git`s that become complete, those in the project included. It
  catches up when the disk answers.
- A git directory outside the project or in `.git/modules` that is replaced as a
  whole, by renaming it or a directory above it, is noticed at the next full
  walk.
