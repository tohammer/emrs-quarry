# Backlog: file finder

The index service and `quarry.el`. Part of [the backlog](../backlog.md).

## nucleo-matcher back to a crates.io release

quarry pins `nucleo-matcher` to an upstream git commit because 0.3.1 has
the case-sensitive prefix bug (ADR 0003). Revisit when a release after
0.3.1 appears on crates.io.

## Watcher on macOS and Windows

The recursive-watch path for non-Linux platforms is type-checked for
Windows and exercised on Linux through a test hook. On macOS it runs
against FSEvents only in the ERT suite in CI, where the Rust tests do not
run; it never ran on Windows. Suspected issues: FSEvents' sticky flags causing extra
directory walks; Windows buffer overflows, which notify does not report as
lost events. Also, when creating the backend watcher fails,
notify-debouncer-full leaves its own thread running (upstream). Origin:
task 4, 2026-10-09. Revisit before claiming macOS or Windows support.

On Windows, installing a module over a loaded DLL may fail (`rename-file`
cannot replace a loaded DLL). A question for emrs's installer
(`emrs-install--place`). Origin: review of the install-from-GitHub spec (2026-10-09);
deferred because Windows is untested anyway. Revisit with Windows
support.

## Faster scoring for very large indexes

On 1M files, short queries (2–4 characters) still match most paths and
exact nucleo scoring costs ~180 ms p99 on a 4-core laptop at low clock
(benchmark, 2026-10-09). Option: above ~200k candidates, preselect the top
10×limit with nucleo's greedy scoring (4–7× faster) and rank those exactly;
needs a greedy mode on `Pattern`/`Atom` (private fields in nucleo) or our
own per-atom dispatch, and relaxes the "identical to exact scoring"
guarantee for huge sets. Origin: task 8 of the v1 spec. Revisit if the 1M
target is missed on a quiet machine or users report slow prompts.

## Ranking of equal scores

Equal nucleo scores fall back to the shorter path, so `activitymanager`
ranks `external/mesa3d/.../ActivityManager.h` above
`frameworks/base/.../ActivityManager.java`. A tie-break or bonus that
prefers more prominent paths (recently visited, shallower in a well-known
tree) may help. Origin: task 8 benchmark observation, 2026-10-09.
Revisit with real use.

## ASCII and Unicode haystacks score differently

nucleo can score the same text differently when it is stored as an
ASCII and as a Unicode haystack: pattern `s` on
`tests/x$y/src/test_core.rsx` scores 34 as ASCII and 16 as Unicode. A
path with any non-ASCII character is a Unicode haystack throughout, so
it ranks differently from an ASCII path of the same shape. With `:dir`
(ADR 0020) the ASCII rest of a path below a non-ASCII directory stays a
Unicode slice, so the project index and a one-shot instance rooted at
that directory can rank it differently. Converting an ASCII rest to
`Utf32Str::Ascii` would fix the `:dir` case; the cause in nucleo was not
looked into. Origin: task 1 of the find-below-directory spec,
2026-10-14. Revisit if rankings with non-ASCII paths look wrong in use.

## `project-files` for a subdirectory

`project-files` is served from the index only for the whole project root
(`DIRS` other than the root fall back to the normal method). `:files`
could take a `:dir` like `:query` does, now that the matcher can limit
paths to a directory. Origin: scope of the find-below-directory spec,
2026-10-14, which left the `:files` stream without `:dir`. Revisit when a
caller of `project-files` with a subdirectory is slow.

## `remove_dir` scans the whole index

`Index::remove_dir` is O(n). A batch with many sibling directory removals
on a 1M-path index (`rm -rf` of a large non-ignored tree) costs k × n inside
`handle`, twice during a walk (apply and replay), and can stall queries.
Origin: v1 review (Rust correctness), 2026-10-09; deferred because large
deletions usually happen in ignored build directories. Revisit with a
prefix structure or one combined scan per `FsChanges` batch if prompts
stall after big deletions.

## Watches left on newly ignored directories

A cancelled walk's worker threads finish the directory listings they have
started and can mark directories that the new ignore rules exclude, so they
keep their watches until the next walk. Only wasted watches; events there
are still ignored. Origin: v1 review (Rust correctness), 2026-10-09;
deferred as low impact (rarer still since rescans coalesce). Revisit if
watch limits become tight.

## Unbounded memory during walks and `(:files)`

Changes recorded during a walk (`Walk.changes`) grow without a cap, and
each `(:files)` call copies the whole index into a `Vec<String>`. Origin:
v1 review (Rust correctness), 2026-10-09; deferred because walks are
seconds long and `(:files)` is opt-in. Revisit if memory use is reported
on huge trees (cap the change log and force a follow-up walk; snapshot
shared strings).

## Symlinked project roots get separate instances

`quarry--root` does not resolve symlinks, so one directory reached by two
spellings gets two instances and two sets of watches. Using
`file-truename` only for the instance key would fix it, but
`project-files` must keep returning paths under the project's own
spelling. Origin: v1 review (Elisp), 2026-10-09; deferred as rare.
Revisit on a report.

## Generic message when an instance dies during a consult prompt

When the instance exits while `quarry-consult-find-file` waits for a
reply, the step reports "quarry: The instance terminated" instead of the
reason: emrs fails open calls before it runs `on-exit`, where
`quarry--on-exit` records the reason in `quarry--failures`. The
`display-warning` from `on-exit` still shows the reason. Fix: report from
a `run-at-time 0` timer, after `on-exit` ran. Origin: review of the
consult spec (2026-10-09); deferred because the warning already carries
the reason. Revisit if users find the message confusing.

## Parallel scoring with `:dir` splits before the filter

On a full scoring with `:dir`, `Matcher::query_styled` splits the slot
range of the whole index into one chunk per thread and `score_chunk`
skips paths outside the directory. A directory's files likely sit
together in slot order (slots follow walk batches), so the first
keystroke in a large subdirectory may be scored by one or two threads.
Narrowed keystrokes are balanced. Results are unaffected. Fix: collect
the slots below the dir first and score those as `Candidates::Slots`.
Origin: review of the find-below-directory change (Rust), 2026-10-14;
not measured. Revisit if a large subdirectory's first keystroke is
noticeably slower than `quarry-find-file`'s.

## Review of 2026-12-26: index and watcher

Origin: full review of emrs, quarry and emrs-dirdiff, 2026-12-26, at commit
1db3d8f (line numbers are of that commit). Not fixed yet; "run" means
reproduced on Linux, "read" means found by reading only. Until the two high
ones are fixed, `quarry-stop` rebuilds a wrong index; `:watching` stays t in
both.

- **High: a directory replaced in the same batch as an ignore-file change
  stays unwatched** (`src/watch.rs:844-848`, `:333`, `:925`; run). The new
  directory exists before the raw removal is handled, `Outcome::Rescan`
  drops the events that would handle it, and the follow-up walk finds the
  name known and adds no watch. 9 of 12 `git checkout`s that replaced `gen/`
  and changed `.gitignore`; files created there later never appear, also
  after `(:rescan)`. Fix: before returning Rescan, `forget_dir` every known
  directory the batch reports removed or renamed, or let such a walk always
  re-add watches.
- **High: a project root that is deleted or renamed and recreated is never
  watched again** (`src/watch.rs:824`, `:922`, `:551-575`;
  `lisp/quarry.el:212-219`; run). Events for the root itself are skipped,
  and `begin_walk` never re-adds its watch. After a new clone the index
  stays empty; after `mv p old` and a new `p` it offers the old files. Fix:
  on such an event forget everything and re-watch the root with a forced
  rescan, or fail the watcher so that `:watching` is nil; `quarry--ensure`
  could also compare the root's file identifier.
- **Medium: a file replaced by a directory of the same name leaves a stale
  entry** (`src/watch.rs:891-896`; run, 7 of 12 checkouts). Fix: push
  `Change::Remove` in the `Kind::Dir` arm when `removed` is set.
- **Medium, to decide: an ignore file above the root can empty the index of
  a separate repository** (`src/walk.rs:125-130`; run). `~/.gitignore` with
  `*` (dotfiles repository) hides every project below it;
  `require_git(false)` makes a repository no boundary. The rule is
  documented, the empty result is not, and `project-find-file` lists the
  files. Recommended: stop at the repository boundary; else warn when a walk
  finds no file.
- **Medium: with `:include-hidden nil`, walk and watcher disagree on hidden
  files an ignore file whitelists** (`src/walk.rs:462`; run), such as
  `!.github`: the walk lists them, the watcher neither adds nor removes
  them. Fix: `reject_dot_names: true` in `make_builder` (`:189`), as grep
  has it.
- **Medium: with a symlinked root, walk and watcher read different ignore
  files above the root** (`src/walk.rs:450-451`; run). Fix: use the
  ancestors of the canonical root in `IgnoreRules`.
- **Medium: `project-files` returns stale lists when not watching**
  (`lisp/quarry.el:627-664`; read). With `quarry-provide-project-files` and
  a failed watcher nothing sends `(:rescan)`, so `project-find-regexp`
  misses new files. Fix: use the normal method when `quarry--rec-watching`
  is nil.
- **Low: `.git/info/exclude` does not apply in linked worktrees**
  (`src/walk.rs:128-130`, `:370`; run), nor (read) in submodules. Fix:
  resolve the common directory, or document it.
- **Low: a symlink's entry does not follow its target**
  (`src/watch.rs:884-889`; run): the link stays missing or listed until the
  next walk when the target appears or goes.
- **Low: cancelled queries are still scored in full** (`src/service.rs:447`;
  read). Fast typing on a very large index queues dead queries before the
  live one. Fix: return early when `reply.token().is_cancelled()`.
- **Missing tests:** the cases above, and `IgnoreRules` against the walker
  with a whitelisted hidden name, a symlinked root and rules above the root.

## Review of 2026-12-26: finder commands

Origin, commit and evidence marks as in the section above.

- **High: embark acts on the wrong file in the directory commands**
  (`lisp/quarry.el:369`, `:565`, `lisp/quarry-consult.el:150-190`; plain
  command run, consult one read). Candidates are relative to DIR but have
  the category `project-file`, which embark expands against the project root
  of the current buffer. In `sub/`, `README.md` means the project's own
  `README.md`, so delete, rename or copy hits another file. Fix: bind
  `default-directory` to DIR in both commands and use a category that
  resolves against it (`file`, or an own one with an embark transformer),
  with the style override for it.
- **Low: RET on an exact candidate can open a different file**
  (`lisp/quarry.el:582-583`; run). With `cost$` and `xcost`, typing `cost$`
  visits `xcost`, because `$` is an anchor; the same for names starting with
  `!`, `^` or `'`. Fix: apply the unique-match rule only when the input
  names no existing file.
- **Low: SPC in the default completion UI rewrites the query**
  (`lisp/quarry.el:575-578`; run) when one file matches. Fix: bind SPC to
  `self-insert-command` in the setup hook, as `quarry-grep--read-files`
  does.
- **Low, to decide: the directory commands are empty in many ignored
  directories** (`lisp/quarry.el:548-556`; run), for example with `dist/*`
  in the root's `.gitignore`. Recommended: no ignore files for a one-shot
  whose directory is itself ignored; else document it.
- **Low: marginalia annotations are likely lost in `quarry-find-file`**
  (`lisp/quarry.el:596`; read): it takes the text after "Find file in " as
  the root, which is the project's name here. Fix: put the abbreviated root
  in the prompt.
- **Low: `README.md:23` still says version 0.1.0.**

## Extensions weighed on 2026-12-26: finder

Origin: comparison with project.el, projectile, consult-fd, fzf and VS Code
during the review of 2026-12-26. Ranked by value for daily use. Pick when a
need shows up.

- **`path:line[:col]` and the file at point as default.** Paste a location
  from a compiler or stack trace; offer the name at point through `M-n`,
  which `project-find-file` has and the remapped command loses. Extends the
  survey's fourth item (grep backlog). Open: a literal `:` in names, the
  column base, the substring style.
- **Toggle ignored and hidden files inside the prompt.** Today `C-u` leaves
  quarry for `project-find-file`, and the directory commands cannot reach
  ignored files. Revisits a choice of the v1 spec. Open: a second one-shot
  index, the key, large ignored trees.
- **Other window and other frame,** as `C-x 4 p f`. Today always
  `find-file`. Open: separate commands or a consult `:state` (file preview
  is out by spec).
- **Jump between finder and grep:** grep the typed directory or the
  candidates from the file prompt; pick a file of a result by name. Embark
  covers part of it. Open: the key.
