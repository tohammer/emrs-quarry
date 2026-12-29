# 0029 — Ignore files are read from the top level of the repository downwards

Date: 2026-12-27
Status: accepted; amended by ADR 0032 (the `info/exclude` of linked worktrees and
submodules is watched)

## Context

The `ignore` crate read the ignore files of every directory above the
root, up to `/`. A `~/.gitignore` with `*`, common for a dotfiles
repository in the home directory, so emptied the index and the grep of
every project below it. git stops at the top level of the repository.

The crate cannot be told to do the same. It is told not to require a
repository, since ignore files also apply outside one, and then has no
notion of a top level; with a repository required it stops for
`.gitignore`, but not for `.ignore`. It can only leave out all
directories above the root, also those between the top level and a root in
a subdirectory.

Options:

- **Leave out everything above the root** when the root is a top level,
  else use the crate as before. A root in a subdirectory of a repository
  still gets the rules from outside it, and so does a repository inside
  the tree.
- **Warn when a walk finds no file.** Changes nothing about the wrong
  result, and misses a file that hides only some.
- **Read and apply the ignore files ourselves.** The watcher does so
  anyway, for single paths (`IgnoreRules`).

## Decision

The third. That the top level is the boundary is the author's decision;
the rules:

- A root in a git repository gets the `.gitignore`, `.ignore` and
  `info/exclude` rules from the top level of that repository downwards.
  A linked worktree and a submodule are repositories.
- The entries of a repository inside the tree get the rules from its own
  top level downwards. The rules outside it still decide whether its
  directory is entered. git does the same when it is asked in there; the
  outer repository does not list those files at all.
- Without a repository nothing changes: every directory above counts.
- When the files above the root hide all of it, as for a project in an
  ignored `build/`, only those from the topmost ignored directory (here
  `build/`) downwards apply: so in `build/proj/sub` the files of
  `build/proj` count, as in the index of that project. If these hide all of
  the root again, as in `build/proj/target` when the project ignores its
  `target/`, those above the next ignored directory do not count either,
  and so on. Last come only those from the root downwards; if these hide
  everything too, like the `*` that build tools and virtual environments
  write into their directory, none does, the global excludes included. This
  holds for the index, a one-shot walk and grep alike
  (`walk::ignore_files_for`). For the last two, where somebody named the
  directory, its own `*` is enough; the index of a project that is not
  ignored respects it.
- git's global excludes, `quarry-ignores` and the rule for hidden files
  apply everywhere else, as before.

The `ignore` crate still walks and matches the patterns, with its own
ignore files switched off. `IgnoreRules` decides in the walk of the index,
in the walk of grep and in the watcher.

## Consequences

- The three cannot disagree any more, and the `info/exclude` of a linked
  worktree has its place among the other files, `!negation` included.
- On random trees the result is that of `git ls-files -co
  --exclude-standard`, repositories inside included, and without a
  repository that of the `ignore` crate; two Rust tests compare them
  (`QUARRY_RANDOM_TREES=3000` for more trees). A third checks that in an
  ignored directory, a directory gets the files that the index of any
  directory above it has there. One index can differ: the one whose
  root is ignored and has a `*` of its own. It uses no ignore files, while
  a directory chosen in it keeps its own.
- `git init`, or removing `.git`, changes which files apply, so the watcher
  answers a `.git` that appears or goes with a full rescan, and looks again
  at one that is not complete yet.
- Which of the three cases holds is looked at when a full walk starts, and
  kept for everything the watcher does until the next one. A change to an
  ignore file above the root takes effect with the next full walk.
- Three more `stat` calls per directory. Measured on 2026-12-27, warm
  cache, CPU time of a walk: 15 % more on a generated tree of 300,000
  files in 32,000 directories, 25 % more on 24,000 files in 4,600
  directories, 15 % less on a directory of checkouts with 83,000 files.
- Only a git repository is a boundary. In a Jujutsu workspace without a
  `.git`, or a Mercurial or Subversion checkout, files above still count.

## Amendment 2026-12-29: finding a file in a directory of a project

The index of a project that is not ignored respects a `*`, so under `*`
with `!.gitignore` it holds that file only, while grep there searches
everything. Finding a file in a directory therefore does not use the
project's index when that has nothing there but `.gitignore` or `.ignore`
files, or nothing: it walks the directory once, as for any named
directory. The rule stays in the module; Lisp only asks the index, which
does not look at the disk for it (ADR 0030). The project's index and
`quarry-find-file` are unchanged.
