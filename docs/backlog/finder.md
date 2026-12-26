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

## Review of 2026-12-26: open points

Origin: full review of emrs, quarry and emrs-dirdiff, 2026-12-26. Its other
findings are fixed on the branch `fix/review-2026-12-26`; these wait for a
decision or were found while fixing.

- **To decide: an ignore file above the root can empty the index of a
  separate repository** (`src/walk.rs`, `parents(true)` with
  `require_git(false)`). `~/.gitignore` with `*` (dotfiles repository)
  hides every project below it, while `project-find-file` lists the files.
  Recommended: stop at the repository boundary; else warn when a walk
  finds no file.
- **To decide: the directory commands are empty in many ignored
  directories,** for example with `dist/*` in the root's `.gitignore`
  (`quarry--dir-target`). Recommended: no ignore files for a one-shot
  whose directory is itself ignored; else document it.
- **A symlink's target outside the watched directories** is noticed only at
  the next change inside the project.
- **The exclude file of a linked worktree or submodule is not watched**
  (`quarry-rescan` applies a change; README).
- **embark, marginalia and vertico are not installed in CI;** the ERT tests
  imitate embark's transformers. Adding embark to
  `tests/install-test-packages.sh` would allow a real test.
- **`quarry-test-ui-fido-keeps-quarry-style` logs an `invalid-function`
  error** from icomplete's `post-command-hook` and passes; not looked into.
- **`actions/checkout` in `ci.yml` is not pinned to a commit.**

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
