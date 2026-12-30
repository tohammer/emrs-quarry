#!/bin/sh
# Install consult (with compat) and wgrep from GNU ELPA and NonGNU ELPA into
# target/elpa and print the value for QUARRY_TEST_LOAD_PATH on stdout, e.g.
#   QUARRY_TEST_LOAD_PATH=$(tests/install-test-packages.sh) tests/run-ert.sh
# With --ui, install embark, embark-consult, marginalia and vertico from GNU
# ELPA too.  CI does, the release does not: a new version of one of them
# must not stop a release.  The printed path names every package of
# target/elpa, also those of an earlier run.
# Emacs's own output goes to stderr.
set -eu
packages="consult wgrep"
case ${1:-} in
    '') ;;
    --ui) packages="$packages embark embark-consult marginalia vertico" ;;
    *)
        echo "usage: install-test-packages.sh [--ui]" >&2
        exit 2
        ;;
esac
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
"${EMACS:-emacs}" --batch --eval "(progn
  (require (quote package))
  (setq package-user-dir (expand-file-name \"target/elpa\"))
  ;; Its default was computed from the user's package directory.
  (setq package-gnupghome-dir (expand-file-name \"gnupg\" package-user-dir))
  (package-initialize)
  ;; While an archive is updated its list and signature may not match for a
  ;; moment.  Emacs then only says so and goes on without the archive.
  (let ((tries 4))
    (while (progn
             (package-refresh-contents)
             (setq tries (1- tries))
             (and (> tries 0)
                  (memq nil (mapcar (lambda (p) (assq p package-archive-contents))
                                    (quote ($packages))))))
      (message \"A package archive is missing; trying again in 30 s\")
      (sleep-for 30)))
  (mapc (function package-install) (quote ($packages))))" >&2
for dir in "$root"/target/elpa/*/; do
    case $dir in
        */archives/ | */gnupg/) ;;
        *) printf '%s:' "${dir%/}" ;;
    esac
done
printf '\n'
