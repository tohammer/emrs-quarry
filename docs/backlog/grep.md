# Backlog: grep

The grep service and `quarry-grep.el`. Part of [the backlog](../backlog.md).

## Delivery of very large results is slower than the search

A search for `defun` in a tree of 19,800 files finds 33,800 lines in
about 100 ms inside the service, but takes 200 to 260 ms until the last
item has reached Lisp (release build, batch Emacs, without inserting
anything): emrs converts one plist per line on the Emacs thread, and the
search waits for it at the stream's capacity. Inserting the lines into
the buffer comes on top and was not measured with the real renderer. Ordinary searches (hundreds of
lines) are not affected. Context lines multiply the lines of a result
by up to `1 + before + after` and are not capped (ADR 0014), so a large
search with context reaches this cost sooner. Option: send each file's lines as one string
with parallel integer lists for line numbers and match positions, so
the conversion cost is per file, not per line; this changes the item
shape. Origin: task 4 of the grep spec (2026-10-10), measurement by the
implementer. Revisit when the result buffer is in daily use and large
searches feel slow.

## wgrep on other line ends and encodings, and on huge results

Editing through wgrep was tested on UTF-8 files with `\n` line ends.
Not tested: files with `\r\n` line ends (quarry shows the line without
the `\r`), UTF-16 files found through their byte order mark, and files
in other 8-bit encodings whose lines are valid UTF-8 by accident. wgrep
compares the old line text before it applies a change and should reject
a mismatch, but that was not checked. Entering edit mode walks every
result line and the stale check stats every file, so `e` on tens of
thousands of lines may be slow; not measured. Origin: task 7 of the grep
spec and its review (2026-10-10). Revisit on the first report, or test
the three file kinds before announcing quarry-grep to others.

The review of 2026-12-26 tried wgrep commits on CRLF, Latin-1 and UTF-16LE
(byte order mark) files with wgrep 3.0.0: correct. No test covers them
yet, and lines ending in CRLF in a file with mixed line ends stay
unapplied.

## A file that fills the line cap before its NUL byte counts as text

A binary file gives no lines, but when its first lines fill the rest of
the line cap before the NUL byte is read, those lines are delivered.
Origin: task 4 of the grep spec (2026-10-10); accepted because the
search has stopped at that point anyway. Revisit if binary lines show up
in capped results.

## A colour of its own for each additional include line filter

Today the primary filter's matches have one face and all other include
line filters share a second one. Give each additional filter its own
colour, at least while there are not too many, so that a line shows
which filter matched where; beyond the number of faces provided, reuse
them in turn or fall back to the shared face. To settle:

- The faces must be customizable: a list of faces as an option, in the
  manner of `quarry-match-faces` of the file finder, with the faces
  themselves defined by `defface`.
- Whether non-primary filters are coloured at all stays the user's
  choice. `quarry-grep-highlight-include-filters` switches it off today;
  check that it still covers this, or fold both into one option (off,
  one shared colour, one colour per filter).
- The filter block shows each pattern in its filter's colour, as it does
  now for the two faces.
- The service reports only whether a match is primary or not. It has to
  say which filter each match belongs to, which changes the item shape
  (`:secondary` becomes positions with a filter number); overlaps
  between two additional filters then need a rule.

Origin: requested by the author on 2026-10-11, after trying the
highlighting. Revisit with the next change to an existing field of the
item shape (the delivery cost of large results), so the format changes
once. Context lines (2026-10-11) only added a flag to line items and
were done without it.

## Filters: editing in the buffer, file content, narrowing in memory

Three extensions of the filters, weighed before the grep spec and left
out of it:

- **Editing a filter in the buffer as you type.** Feasible: the pattern
  of a filter line becomes an editable field, the rest stays read-only,
  and a change runs the search again after a short idle delay; with
  cancellation and under 100 ms per search on an ordinary tree that is
  search-as-you-type. The cost: the buffer must be writable with
  read-only regions, the same technique wgrep uses, so the two states
  must be kept apart; results arrive below while point is in a filter
  line; undo and invalid half-typed regexps need handling. Today a
  filter is edited in the minibuffer with `RET`.
- **Filters on file content**: only files that contain X somewhere, or
  no file that contains X. Needs a second pass over the files with hits
  and a third filter target next to line and path.
- **Narrowing in memory.** Adding a filter only narrows the result, so
  the service could filter results it holds instead of searching again.
  Not worth it while a rerun costs under 100 ms; interesting on very
  large trees.

Origin: evaluation before the grep spec (2026-10-10); the author asked
for in-buffer editing "if possible". Revisit when the filter block has
been used for a while.

## Grep on the file index and the watcher

With a current index, grep need not walk the tree or evaluate ignore
files: the index lists the candidate files at once, which matters on
very large trees and most with include path filters, since a walk cannot
skip directories for them. The watcher could mark results as stale or
refresh them when files change. Both need the two services to share
state, which is not designed (ADR 0010): emrs has no service-to-service
calls, the index is owned by one service without locks, and a full
snapshot copies the whole index (file finder backlog, "Unbounded memory
during walks and `(:files)`"). The index also holds only non-ignored
files of a project root, so grep keeps its own walk for other
directories and for searches with ignore files off. Origin: evaluation
before the grep spec (2026-10-10); this is why both tools live in one
module. Revisit when searches on a very large tree are measured and the
walk is a real share of the time.

## Live grep: deferred from the review

- **The same input after a cancel does not search again.** With
  `consult-async-min-input` 3: type `abc`, delete the `c` before the
  search ends, type `c` again. `consult--async-throttle` still holds
  `abc` and passes nothing on, so the candidates stay as they were until
  another input. consult's own behaviour, shared by `consult-ripgrep`;
  the step now ends its indicator on `cancel`. A fix needs a debounce of
  quarry's own in place of consult's throttle. Revisit if it is noticed
  in use.
- **A failed search empties the candidate list.** While `-t ru` is
  typed on the way to `-t rust`, each pause is "unknown file type" and
  the candidates vanish until the input is valid again. Option words
  being typed are no error any more; a type or glob value being typed
  still is. Keeping the old candidates under an error note was weighed
  and left: they would belong to another input. Revisit by feel.
- **A multi-line region as initial input** is quoted with its newline
  and finds nothing. Revisit if wanted: take the first line, or refuse.
- **Not supported in the live input:** `-w`, `-C`, `-m`, `--pcre2` and
  clusters of short options (`-Fi`); they are errors in the prompt (ADR
  0019). Add an option when it is missed; `-w` and `-C` need little.

Origin: review of the live grep (2026-10-12).

## Survey: find and grep features worth making native

Which of Doom's `SPC s` and `SPC f` commands, and the consult commands
behind them, gain from the module. Ranked by gain against cost. Nothing
here was measured: "slow" is what the mechanism implies on a large tree
(a process and a full walk per input), not a number. None is designed.

1. **Grep on the file index** (already above, "Grep on the file index
   and the watcher"). Not a command, but the live grep raises its
   value: it walks the tree once per input, where a result buffer walks
   once per search. Measure the walk's share now that the live grep
   exists.
2. **Definitions across a project by pattern** (what dumb-jump does
   with `rg`; a stand-in for `consult-lsp-symbols`, `consult-eglot-symbols`
   and tags where no server or tags file exists). The grep service
   searches; missing are a table of definition patterns per file type
   and a command that shows the hits as candidates. Medium cost, all of
   it in Elisp and data. Approximate by nature.
3. **A symbol index** (the definitions of all files, as imenu gives
   them for one; `consult-imenu-multi` covers only open buffers). Exact
   results need a parser per language in the module (tree-sitter
   grammars: build time, module size, one query file per language) and
   an index kept current by the watcher, which needs the shared state of
   ADR 0010. The largest item here; consider only if the item before it is used
   and found too coarse.
4. **Resolve a file name at point against the index** (`+lookup/file`,
   `find-file-at-point`): a relative path in a log or a compile buffer,
   found as the suffix of an indexed path. The index answers it with a
   query; missing is a suffix match that does not rank fuzzily. Small,
   and of narrow use.
5. **Recency in the file finder's ranking** (`recentf-open-files`,
   `projectile-recentf`). The two commands are fast as they are: the
   list is short. What the module could add is recently visited files
   ranked first among equal scores (file finder backlog, "Ranking of
   equal scores"); Emacs would have to send the list.

Not worth moving:

- **Search in open buffers** (`consult-line`, `consult-line-multi`,
  `+default/search-buffer`, `+vertico/search-symbol-at-point`): the text
  is in Emacs and may differ from the disk; sending it costs more than
  searching it there. See "Searching unsaved buffer contents" below.
- **`locate`**: already an indexed native program, for the whole
  system; the module has nothing to add.
- **`imenu` for one buffer**: in Emacs, and instant.

Origin: survey asked for by the author on 2026-10-11, done 2026-10-12
from Doom's bindings and command definitions and consult 3.7. Pick from
it.

## Further features weighed before the spec

Candidates, each one line; none is designed.

- **Saved and named searches**, and a list of search buffers, as rg.el
  has. Today there is one result buffer; `clone-buffer` keeps a result.
- **Export to a plain `grep-mode` buffer**, as a bridge to embark and
  other tools.
- **Multi-line matches.** The engine supports them; display and wgrep
  get harder.
- **Searching unsaved buffer contents.** The module sees only the disk;
  Emacs would have to send the text of modified buffers.
- **Remote directories.** A module cannot search over TRAMP; the
  commands refuse and name rg.el. Handing the search over to rg.el
  automatically, when it is installed, would be possible.
- **PCRE2** (look-around, back-references): on demand; it needs a C
  library at build time (ADR 0011).

Considered and not planned: a trigram index for content search (a large
project of its own; the search is fast enough below AOSP size), and
`~/.ripgreprc`, compressed files and preprocessors (ADR 0011).

Origin: evaluation before the grep spec (2026-10-10). Pick from here
when the items above it in this file are done or a need shows up.

## Replace: left out

The replace spec (2026-10-14) left these out on purpose. Origin: spec
2026-10-14-grep-replace, "Scope", "Out", and ADR 0021.

- **Writing in the service** (option 3 of ADR 0021). Revisit if the
  measured cost of large change sets (`docs/architecture/grep.md`, "Cost
  of large change sets") is too high, for instance when applying 10,000
  files takes over 30 seconds. With a sync of every file that was the
  case on 2026-10-15; see "No sync before the rename by default" below.
- **Replace in the live grep** (`quarry-consult-grep`). The hand-over
  (`C-c C-o`) to the result buffer is the way today. Revisit when going
  through the result buffer first gets in the way.
- **Filling the replaced text into wgrep's edit mode.** `e` stays as it
  is and is refused during a preview. Revisit if one wants to edit a
  replacement by hand line by line.
- **Empty matches** (`^`, `\b`, `x*` matching nothing). The service drops
  them, so they get no replacement; match something and use `$1`.
  Revisit if inserting at line starts or word boundaries comes up often.
- **Case-preserving replacement**, as `query-replace` does it. Revisit
  on the first rename of a name that occurs in several cases.
- **Undo for files that were not visited.** git is the undo. Revisit if
  a change set is lost to a mistake; a backup of the changed files
  before writing would be the way.

## Replace: deferred from the review

- **A file decoded as `raw-text` takes non-ASCII new text.** A file that
  no buffer visits and that Emacs decodes as `raw-text` (no UTF-8
  sequence in it, so the ambiguity check of ADR 0022 does not fire)
  gets new non-ASCII text as Emacs holds it. Open buffers visited
  literally are rejected already. Origin: fix of the review of the
  replace branch (2026-10-15). Revisit if binary-ish text files are
  replaced in; the fix is the same rejection as for literal buffers.
- **Leftover `.quarry-XXXXXX` files.** A crash between creating the new
  file and the rename leaves the temporary file. Origin: second review
  of the replace branch (2026-10-15). Revisit on the first leftover
  file.
- **Untested: the owner fallback and extended attributes.** Writing in
  place when the new file would get another owner or group needs a
  second user to test; extended attributes were only copied for files
  without ACLs. Origin: as above. Revisit on a shared or SELinux
  system.
- **`user.*` extended attributes are lost on the rename path.**
  `file-extended-attributes` returns only the ACL and the SELinux
  context, so the new file that is renamed over a file does not get its
  `user.*` attributes (such as `user.xdg.origin.url`). Origin: second
  review of the replace branch (2026-10-15). Revisit if a file loses
  attributes that matter; writing such files in place would keep them.
- **ASCII with stray high bytes takes new text as Latin-1.** A file
  that is ASCII apart from bytes that form no UTF-8 sequence is decoded
  as Latin-1 (the ambiguity check needs a UTF-8 sequence), so new
  non-ASCII text is written in Latin-1, as Emacs would write it after
  visiting the file. Origin: as above. Revisit if such a file gets
  Latin-1 text where UTF-8 was meant.
- **No sync before the rename by default.** The replace follows
  `write-region-inhibit-fsync` (default t), as Emacs's own saves do;
  syncing every file took 10,000 files 40 s to over 2 minutes on an NVMe
  SSD under LUKS instead of about 13 s. Off ext4, a power loss right
  after a replace can leave empty files. Origin: second review of the
  replace branch (2026-10-15), decided by the author. Revisit if that
  happens; the way out is writing all new files first and syncing them
  together (`syncfs`) before the renames, or writing in the service
  (option 3 of ADR 0021).

## Replace over the limit: deferred from the review

- **`C-c C-k` waits for the file that filled the cap.** During the
  counting phase (ADR 0025) the file whose kept lines filled the cap is
  read on to its end or to the bound, and a cancel is noticed only at
  the next walk entry, so a large log with few matches after the cap
  delays `C-c C-k` until it is read. Before the cap every file behaves
  so already (module docs of `src/grep/search.rs`). Origin: review of
  the spec 2026-10-17-replace-over-the-limit. Revisit if a cancel is
  slow in use; asking `out.is_cancelled()` in `count_kept` would close
  it.
- **Left out of the spec:** raising the limit of a plain search from the
  status line (the same count would serve); raising above
  `quarry-grep-replace-max-lines` from the question (the README says to
  set `quarry-grep-max-lines`); counting for searches without a template
  and in the live grep (ADR 0025). Origin: spec
  2026-10-17-replace-over-the-limit, "Scope". Revisit if one is missed.

## Review of 2026-12-26: results buffer, replace, live grep

Origin: full review of emrs, quarry and emrs-dirdiff, 2026-12-26, at commit
1db3d8f (line numbers are of that commit). Not fixed yet; "run" means
reproduced, "read" means found by reading only. The first four concern what
replace writes. The write path for files no buffer visits held up in all
cases tried, and 2,500 random searches showed no wrong result.

- **High: `C-c C-c` applies what was computed before its question**
  (`lisp/quarry-grep.el:2790-2802`; run). The prompt is an ordinary
  minibuffer: leave it with `C-x o`, switch a match off, answer `y`, and the
  match is written anyway. `quarry-grep--result-file` reads the current
  search for each file, so a search in another directory started meanwhile
  sends the old edits there. After `g` (read) the old positions are used for
  the results. Fix: after `y`, check that the buffer lives, that
  `quarry-grep--serial` and `quarry-grep--current` are unchanged and that a
  new work list equals the confirmed one; bind the directory once. Every
  apply test stubs `y-or-n-p` with a constant, so none can see this.
- **Medium: a file open in a buffer skips the encoding checks** (`:2576`;
  run). With `coding: utf-8-dos` on a file with `\n`, replacing one word
  turned every line end into CRLF; a UTF-8 file with a stray byte opened as
  Latin-1 got a Latin-1 `é`. Both are rejected when not open. Against ADRs
  0022 and 0023. Fix: `quarry-grep--holds-buffer-p` before the change, and
  the UTF-8 sequence check for other codings; visited variants of the
  round-trip and ambiguity tests.
- **Medium: searching again switches excluded matches back on** (`:535`; run
  with `g`, read for filters, history, "search again first?" and the larger
  limit). The next `C-c C-c` writes them. Fix: remember switched-off matches
  by path, line, text and index and apply them again for the same template;
  at least say how many are on again, and document it.
- **Medium: with an empty template, touching matches count as one**
  (`:1877`, `:537`, `:543`; run). `a` to nothing in `aaa`: `x` on one
  switches off all three, while the counter drops by one, so the question
  can say "2 matches on 0 lines". Fix: an own property value for each match;
  test it with `aaa`.
- **High: live grep shows no file headings with consult 3.10**
  (`lisp/quarry-consult-grep.el:345-346`; run). consult renamed the property
  `consult--prefix-group` to `consult--group`; the title is now nil and the
  first character of each path is cut off. The tests only check the old
  property. Fix: an own `:group` function and property, and a test of what
  it returns.
- **Medium: no memory bound for a file with one huge line**
  (`src/grep/search.rs:305-312`; run). A 150 MB line took 426 MB inside
  Emacs; a dump of some GB can get Emacs killed, with unsaved buffers. Fix:
  `.heap_limit(Some(N))`, for example 64 to 256 MB; the error already counts
  as `skipped`. Document it.
- **Low: CRLF lines in a file with mixed line ends are rejected as "line
  changed since the search"** (`lisp/quarry-grep.el:2388`; run), and `g`
  does not help. Fix: compare the part before the `\r`, or name the reason.
- **Low: a failed restore of an in-place write is hidden** (`:2503-2507`;
  read). On a full disk the file can stay truncated while only the first
  error shows. Fix: save the old bytes to a recovery file and name it.
- **Low: malformed UTF-16 is sent as exact** (`src/grep/search.rs:747`;
  run). A lone surrogate becomes U+FFFD without `:inexact`. No wrong write
  expected. Fix: treat U+FFFD in a converted file as inexact, or document
  it.
- **Low: `docs/user/grep.md:364` is wrong:** a line whose text differs is
  rejected, but the file's other lines are written.

## Extensions weighed on 2026-12-26: grep

Origin: comparison with deadgrep, rg.el, consult-ripgrep and VS Code during
the review of 2026-12-26. Ranked by value for daily use. Pick when a need
shows up.

- **Results as xref:** `project-find-regexp` and the dired searches answered
  by the module. Only file listing goes through quarry today. Open: the xref
  extension point, Emacs against Rust regexp syntax, the synchronous wait,
  file lists against `:dir`.
- **Search a set of files:** dired marks, files changed in git, or the files
  of the current result. The service has only `:dir`, types and globs. Open:
  how the set shows in the buffer, searching again, replace over a set. Base
  for "grep the differing files" from emrs-dirdiff, which also needs two
  roots in one buffer.
- **Act on the files of a result:** open them in Dired, copy the list, a
  view with files and counts. Nearest: the export to a grep-mode buffer,
  which is per line. Open: truncated results.
- **A whole-word switch in the results buffer.** Extends the live grep's
  "`-w` not supported". Most useful before a replace. Open: literal filters
  and templates.
