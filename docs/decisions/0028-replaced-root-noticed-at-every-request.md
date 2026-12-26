# 0028 — A replaced project root is noticed at every request and watched anew

Date: 2026-12-26
Status: accepted

## Context

The watcher watches the root directory, not its path. When the project is
deleted and cloned again, or renamed and created anew, the watch ends or
follows the old directory, and nothing reports the new one: the index
stayed empty or kept the old files while `:watching` was t. inotify
reports the removal and the renaming of the root itself, but not the
renaming of a directory above it, and not the appearance of a new root.

Options:

- **Fail the watcher.** `:watching` becomes nil and Emacs rescans before
  each prompt, with a warning, until `quarry-stop`. Does not notice a
  directory renamed above the root.
- **Watch the directories above the root too.** Notices everything, but
  notify reports every access in a watched directory, and `~` and `/tmp`
  are busy ones; a missing chain of parents needs watches that move.
- **Compare identities at every request**: device and inode number of the
  directory at the root's path against those of the watched one.
- **Compare in Emacs**, before using an instance. The other callers of the
  service would need it too.

## Decision

The service compares at every request from Emacs, and at once when the
watcher reports the root removed or renamed, since an inode number can be
used again. When the root is another one, the service starts over: a new
`notify` backend, an empty index, a new walk. Without a directory at the
path nothing is watched, `:watching` is nil and the index is empty.

A new backend replaces the old one instead of removing each watch, so no
watch of the old tree can be left over. Backends are numbered; events,
translations and changes of an earlier one are dropped, because the late
removal of the old tree would otherwise remove parts of the new one.

## Consequences

- The next prompt after a new clone offers its files, without a command;
  `project-files` and `(:rescan)` wait for the new walk.
- One `stat` per request.
- A project deleted while nobody asks loses its files from the index at
  once; the new directory is watched and walked at the next request.
- Where the standard library offers no inode number (Windows), the
  creation time stands in for it. Untested.
