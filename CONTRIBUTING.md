# Contributing

## Development setup

Work in a checkout, for example `~/src/emacs-quarry`.

### Doom Emacs

Keep the user recipe and add the checkout when it exists
(`my/quarry-dev` is any variable name):

```elisp
(defvar my/quarry-dev (file-directory-p "~/src/emacs-quarry"))
(package! quarry
  :recipe `(:host github :repo "tohammer/emrs-quarry" :files ("lisp/*.el")
            ,@(when my/quarry-dev
                '(:local-repo "~/src/emacs-quarry" :build (:not compile)))))
```

With an absolute `:local-repo`, straight uses the checkout and never
clones or pulls it. `:build (:not compile)` leaves no `.elc` that would
shadow edits. The checkout is a `-snapshot` version, so the first command
asks to build the module with cargo, and the installer puts it in
`emrs-install-directory` (by default `emrs/modules/` in
`user-emacs-directory`) under `quarry/0.4.0-snapshot/`, not in `lisp/`.
It also needs the `emrs` recipe with `:files ("elisp/*.el")` (see the
README). A new Emacs offers a rebuild by itself when `src/`, `build.rs`,
`Cargo.toml` or `Cargo.lock` is newer than the installed module.

| Change | Do | Takes effect |
|---|---|---|
| Elisp in `lisp/` | `eval-buffer`, or restart | at once, no `doom sync` |
| Rust in `src/` | `M-x emrs-install-build` (or `C-u M-x emrs-install-module`) | after restarting Emacs |
| New file in `lisp/` | remove `.local/straight/build-<Emacs version>/quarry` in the Doom directory, then `doom sync`, before restarting | after restarting Emacs |
| emrs too | the same recipe pattern for `emrs` (files `elisp/*.el`), and the cargo patch in the next section | after restarting Emacs |

Without removing the build directory, `doom sync` keeps the old
symlinks after a new file in `lisp/`, and Emacs fails at startup with
`Cannot open load file ... quarry-core` or similar.

### Build against a local emrs

Put this in `.cargo/config.toml` and do not commit it:

```toml
[patch."https://github.com/tohammer/emrs.git"]
emrs = { path = "../emrs/emrs" }
```

`Cargo.toml` pins emrs to a commit. Pin only commits on emrs's default
branch: users get `emrs.el` from that branch (ADR 0007).

## Tests

```sh
cargo test                          # Rust unit and service tests
tests/run-ert.sh                    # builds the debug module and runs the ERT suite
ERT_SELECTOR=cache tests/run-ert.sh # only tests whose name matches the regexp
EMACS=/path/to/emacs tests/run-ert.sh
```

`tests/run-ert.sh` tests copies of the Lisp files in `target/elisp` with
the debug module. It binds `emrs-install-directory` to a temporary
directory and `emrs-install-download` to `never`, so a module installed
for you is not the one under test and nothing touches the network.

With `EMRS_MODULE_FILE` the script tests that module and builds nothing.
Name the file `quarry-module.so`, `.dylib` or `.dll`. `EMRS_EL_DIR` names
the directory of `emrs.el`; without it the script finds `emrs.el` through
Cargo. The emrs release workflow uses both to test each released module:

```sh
EMRS_MODULE_FILE=/tmp/quarry-module.so EMRS_EL_DIR=/path/to/emrs/elisp tests/run-ert.sh
```

The Rust tests named `hanging_disk…` use a disk that really stops
answering: a small FUSE file system that the test binary serves itself
(`src/hanging_disk.rs`). They run on Linux only and need no root, but
`/dev/fuse` and `fusermount3` (Debian and Ubuntu: the package `fuse3`).
Without them each says that it is skipped; with `QUARRY_TEST_REQUIRE_FUSE`
set to any non-empty value it fails instead. CI sets it.

```sh
QUARRY_TEST_REQUIRE_FUSE=1 cargo test hanging_disk
```

The disk is unmounted when such a test ends, fails, or is stopped or killed.
Only when the process that serves it is killed as well (`SIGKILL`) does it stay:
`/proc/mounts` then shows a `quarry-test`, and `fusermount3 -u -z <path>` removes
it.

Some tests need packages, found through `QUARRY_TEST_LOAD_PATH`, a
colon-separated list of directories added to `load-path`:

```sh
QUARRY_TEST_LOAD_PATH=~/.emacs.d/straight/build/consult:~/.emacs.d/straight/build/compat:~/.emacs.d/straight/build/wgrep tests/run-ert.sh
```

- `tests/quarry-consult-tests.el` and `tests/quarry-consult-grep-tests.el`
  need consult 2.0 or later (the suite passes with 2.0, 2.9, 3.0 and 3.7
  to 3.10) and compat. Without them the script says so and skips
  the tests that call consult; the tests of the async steps, of the
  input syntax, of the directory logic and of loading without consult
  still run.
- `tests/quarry-grep-wgrep-tests.el` needs wgrep. Without it those tests
  are skipped, except the one for the refusals of `e`.
- `tests/quarry-packages-tests.el` runs quarry's prompts with embark,
  embark-consult, marginalia and vertico. A test is skipped when a
  package it needs is missing; those of the consult commands and the live
  grep need consult too.

`tests/install-test-packages.sh` installs the packages into `target/elpa`
and prints the value for `QUARRY_TEST_LOAD_PATH`: consult and wgrep, and
with `--ui` the other four too.

```sh
QUARRY_TEST_LOAD_PATH=$(tests/install-test-packages.sh --ui) tests/run-ert.sh
```

With `QUARRY_TEST_REQUIRE_PACKAGES` set to any non-empty value, a missing
consult or wgrep is an error instead of skipped tests. CI and the release
workflow set it. `QUARRY_TEST_REQUIRE_UI_PACKAGES` does the same for
embark, embark-consult, marginalia and vertico. Only CI sets it: the
release neither installs nor needs them, so that a new version of one of
them cannot stop a release.

Rerun the suite with these packages after upgrading consult, wgrep or
transient: quarry uses internals of each (ADRs 0008, 0013, 0016, 0018).

## Benchmarks

```sh
bench/run-bench.sh                  # file finder
bench/run-bench.sh --size 1m        # 100k, 1m or both; also --skip-baseline, --keep
bench/run-bench.sh replace          # grep replace; checks every written file
```

The file finder benchmark generates AOSP-like trees (nested
directories, empty files, committed to a temporary git repository) and
types about 100 query prefixes through `completion-all-completions` with
the `quarry` style and a limit of 100, timing each call. The baseline is
`project-files` of the vc backend followed by `flex`. Trees need up to
about 800 MB and 1.2 million inodes for `1m`, more with the git
repository for the baseline, and go to `target/bench-trees` or
`$QUARRY_BENCH_DIR`. The script exits non-zero when quarry's p99 exceeds
50 ms (100k) or 150 ms (1m).

The replace benchmark builds the release module, generates trees of
1,000 and 10,000 files with 5 matched lines each and one of 1,000 files
with 100 matched lines each, and times the preview and the writing,
twice each. It compares every file with the expected content and exits
non-zero when one differs. Trees go to a temporary directory under
`$QUARRY_BENCH_TMP`, `$TMPDIR` or `/tmp` and are removed. Results are in
`docs/architecture/grep.md`, "Cost of large change sets".

## Releasing

`.github/workflows/release.yml` calls emrs's reusable
`module-release.yml`, pinned with its `cargo-emacs` input to the emrs
release of the `emrs` dependency in `Cargo.toml`. A tag `v<version>` builds the module for
linux-x86_64, linux-aarch64 and macos-aarch64, runs the smoke test and
the ERT suite against each file on Emacs 30.1 and 31.1, and publishes the
files and `SHA256SUMS` to the release. Started by hand (`gh workflow run
release.yml`), it builds and tests without publishing.

Versions follow ADR 0026: between releases three places carry the same
`<next>-snapshot`: `version` in `Cargo.toml`, `quarry-module-version` in
`lisp/quarry-core.el` and the `;; Version:` header of `lisp/quarry.el`.
The test `quarry-test-module-versions-agree` checks that they agree.

1. On a branch, set all three to the release version, for example
   `0.3.0`, run `cargo build` to update `Cargo.lock`, update the versions
   in the README ("Status" and the pinned tag), and merge the pull request.
2. Tag the merge commit and push the tag:

   ```sh
   git switch master && git pull --ff-only
   git tag v0.3.0
   git push origin v0.3.0
   ```

   Use a lightweight tag: the README tells Doom users to pin the commit
   that `git ls-remote` shows for it. Users of the release then get the
   files from the installer, which downloads them from
   `v<version>/` (ADR 0027).
3. Check the release: three module files and `SHA256SUMS`.
4. On a branch, set all three versions to the next snapshot, for example
   `0.4.0-snapshot`, and merge it.

If a platform's tests fail, nothing is published. Fix the cause, delete
the tag (`git push origin :v0.3.0`, `git tag -d v0.3.0`) and tag again.

## CI

`.github/workflows/ci.yml` runs on every pull request and on `master`:
`cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D
warnings` and `cargo test` on Linux, the latter two on macOS too, `cargo
check` with the minimum supported Rust, and `tests/run-ert.sh` on Linux
and macOS with Emacs 30.1 and 31.1, with consult and wgrep from GNU ELPA
and NonGNU ELPA. A Rust test of something that only Linux has (a watch per
directory, a file name that is not UTF-8, FUSE) is compiled there only and
says why.

`master` takes changes only through pull requests, merged with a merge
commit.

## Documentation

- `README.md`, `docs/user/`: user documentation.
- `docs/architecture.md`, `docs/architecture/`: how the system is built.
- `docs/specs/`: specifications; `docs/decisions/`: decision records.
- `docs/backlog.md`, `docs/backlog/`, `docs/next-steps.md`: open points
  and what comes next.
