;;; quarry-tests.el --- ERT suite for quarry  -*- lexical-binding: t; -*-

;;; Commentary:

;; Run with tests/run-ert.sh.

;;; Code:

(require 'ert)
(require 'quarry)
(require 'lisp-mnt)
(require 'emrs-install)

;; `project-current' with MAYBE-PROMPT records the project in
;; `project-list-file'.  Keep the user's file out of the tests (parallel
;; runs would also collide on its lock); quarry-consult-tests.el loads
;; this file and shares the setting.
(setq project-list-file (make-temp-file "quarry-test-projects" nil ".eld" "()\n"))
(add-hook 'kill-emacs-hook
          (lambda () (ignore-errors (delete-file project-list-file))))

(ert-deftest quarry-test-loads ()
  "quarry.el and emrs.el load."
  (should (featurep 'quarry))
  (should (featurep 'emrs)))

;; The module must be installed as quarry-module on `load-path'
;; (tests/run-ert.sh does that).

(defun quarry-test--make-tree (files)
  "Create a temporary directory holding FILES (relative paths); return it."
  (let ((dir (file-name-as-directory (make-temp-file "quarry-test" t))))
    (dolist (file files)
      (let ((path (expand-file-name file dir)))
        (make-directory (file-name-directory path) t)
        (write-region "" nil path nil 'silent)))
    dir))

(ert-deftest quarry-test-service-round-trip ()
  "The module loads; rescan, status and query return the documented plists."
  (let* ((dir (quarry-test--make-tree '("src/main.rs" "src/lib.rs" "README.md")))
         (inst nil))
    (unwind-protect
        (progn
          (setq inst (emrs-start 'quarry "index" (list :root dir)))
          (should (equal (emrs-call-sync inst '(:rescan) 10) 3))
          (let ((status (emrs-call-sync inst '(:status) 10)))
            (should (equal (plist-get status :root) dir))
            (should (equal (plist-get status :files) 3))
            (should-not (plist-get status :indexing))
            (should (plist-get status :watching))
            (should (>= (plist-get status :walks) 1))
            (should (equal (plist-get status :skipped) 0))
            (should (equal (length status) 12)))
          (should (equal (emrs-call-sync
                          inst '(:query :text "main" :limit 10 :positions t) 10)
                         '(:paths ("src/main.rs") :positions ((4 5 6 7))
                           :groups ((0 0 0 0)) :total 1 :indexing nil)))
          ;; :limit, :positions and :substring are optional.
          (should (equal (emrs-call-sync inst '(:query :text "rs") 10)
                         '(:paths ("src/lib.rs" "src/main.rs") :positions nil
                           :groups nil :total 2 :indexing nil)))
          (should (equal (plist-get (emrs-call-sync
                                     inst '(:query :text "smn" :substring t) 10)
                                    :total)
                         0)))
      (when inst
        (emrs-stop inst))
      (delete-directory dir t))))

;;;; Instances, events, queries

(defun quarry-test--wait (pred &optional seconds)
  "Wait up to SECONDS (default 10) until PRED returns non-nil; return it."
  (let ((deadline (+ (float-time) (or seconds 10))))
    (while (and (not (funcall pred)) (< (float-time) deadline))
      (accept-process-output nil 0.05))
    (funcall pred)))

(defmacro quarry-test--with-roots (bindings &rest body)
  "Bind each (VAR FILES) in BINDINGS to a temp tree, run BODY, clean up."
  (declare (indent 1))
  `(let ,(mapcar (lambda (b) `(,(car b) (quarry-test--make-tree ,(cadr b)))) bindings)
     (unwind-protect (progn ,@body)
       (quarry-stop-all)
       (let ((gone (quarry-test--wait
                    (lambda () (zerop (hash-table-count quarry--instances))) 3)))
         ,@(mapcar (lambda (b) `(delete-directory ,(car b) t)) bindings)
         (should gone)))))

(ert-deftest quarry-test-one-instance-per-root ()
  (quarry-test--with-roots ((a '("a.txt")) (b '("b.txt")))
    (let ((ra (quarry--ensure a)))
      (should (eq ra (quarry--ensure a)))
      ;; A non-normalized spelling of the same root finds the same record.
      (should (eq ra (quarry--ensure (directory-file-name a))))
      (let ((rb (quarry--ensure b)))
        (should-not (eq ra rb))
        (should-not (eq (quarry--rec-instance ra) (quarry--rec-instance rb)))
        (should (= (hash-table-count quarry--instances) 2))))))

(ert-deftest quarry-test-stop-and-stop-all ()
  (quarry-test--with-roots ((a '("a.txt")) (b '("b.txt")))
    (let ((ra (quarry--ensure a)))
      (quarry--ensure b)
      (quarry--stop a)
      (should (quarry-test--wait (lambda () (null (quarry--lookup a)))))
      (should (eq (emrs-instance-state (quarry--rec-instance ra)) 'stopped))
      (should (quarry--lookup b))
      ;; The next use starts a new instance.
      (should-not (eq ra (quarry--ensure a)))
      (quarry-stop-all)
      (should (quarry-test--wait
               (lambda () (zerop (hash-table-count quarry--instances))))))))

(ert-deftest quarry-test-query ()
  (quarry-test--with-roots ((dir '("src/main.rs" "src/lib.rs" "README.md")))
    (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
    (should (equal (quarry-query dir "main" 10 t)
                   '(:paths ("src/main.rs") :positions ((4 5 6 7))
                     :groups ((0 0 0 0)) :total 1 :indexing nil)))
    ;; `quarry-match-style' applies to queries.
    (should (equal (plist-get (quarry-query dir "smn" 10) :paths)
                   '("src/main.rs")))
    (let ((quarry-match-style 'substring))
      (should (null (plist-get (quarry-query dir "smn" 10) :paths)))
      (should (equal (plist-get (quarry-query dir "'smn" 10) :paths)
                     '("src/main.rs")))
      (should (equal (plist-get (quarry-query dir "ai rs" 10 t) :groups)
                     '((0 0 1 1)))))
    (should (equal (plist-get (quarry-query dir "rs" 1) :total) 2))
    (should (= (length (plist-get (quarry-query dir "rs" 1) :paths)) 1))))

(ert-deftest quarry-test-indexed-event ()
  (quarry-test--with-roots ((dir '("a" "b" "c")))
    (let ((rec (quarry--ensure dir)))
      (should (quarry-test--wait (lambda () (> (quarry--rec-epoch rec) 0))))
      (should (= (quarry--rec-files rec) 3))
      (should-not (quarry--rec-indexing rec)))))

(ert-deftest quarry-test-synthetic-events ()
  (let ((rec (quarry--make-rec :root "/x/" :files 10 :watching t))
        (warnings 0))
    (cl-letf (((symbol-function 'display-warning)
               (lambda (&rest _) (cl-incf warnings))))
      (quarry--on-event rec '(:indexed :files 5 :millis 3))
      (should (= (quarry--rec-files rec) 5))
      (should (= (quarry--rec-epoch rec) 1))
      (quarry--on-event rec '(:changed :added 4 :removed 1))
      (should (= (quarry--rec-files rec) 8))
      (should (= (quarry--rec-epoch rec) 2))
      (quarry--on-event rec '(:watch-failed :message "boom"))
      (quarry--on-event rec '(:watch-failed :message "again"))
      (should-not (quarry--rec-watching rec))
      (should (= warnings 1)))))

(ert-deftest quarry-test-exit-removes-only-own-record ()
  (let* ((old (quarry--make-rec :root "/x/"))
         (new (quarry--make-rec :root "/x/")))
    (puthash "/x/" new quarry--instances)
    (unwind-protect
        (progn (quarry--on-exit old 'stopped nil)
               (should (eq (gethash "/x/" quarry--instances) new))
               (quarry--on-exit new 'stopped nil)
               (should-not (gethash "/x/" quarry--instances)))
      (remhash "/x/" quarry--instances))))

(ert-deftest quarry-test-failing-start ()
  (let* ((dir (quarry-test--make-tree nil))
         (missing (file-name-as-directory (expand-file-name "nope" dir))))
    (unwind-protect
        (progn
          (should-error (quarry-query missing "x" 10) :type 'user-error)
          (should (quarry-test--wait (lambda () (null (quarry--lookup missing)))))
          ;; A second attempt starts afresh and fails the same way.
          (should-error (quarry-query missing "x" 10) :type 'user-error)
          (should (null (quarry--lookup missing))))
      (quarry-stop-all)
      (delete-directory dir t))))

(ert-deftest quarry-test-query-async ()
  (quarry-test--with-roots ((dir '("src/main.rs" "README.md")))
    (let ((result 'none))
      (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
      (quarry-query-async dir "main" 10 nil
                           (lambda (reply err) (setq result (list reply err))))
      (should (quarry-test--wait (lambda () (not (eq result 'none)))))
      (should (null (cadr result)))
      (should (equal (plist-get (car result) :paths) '("src/main.rs"))))))

(ert-deftest quarry-test-status-and-rescan ()
  (quarry-test--with-roots ((dir '("a" "b")))
    (let ((msgs nil))
      (cl-letf (((symbol-function 'message)
                 (lambda (fmt &rest args) (push (apply #'format fmt args) msgs))))
        (quarry--rescan dir)
        (should (quarry-test--wait (lambda () msgs)))
        (should (string-match-p "2 files" (car msgs)))
        (should (string-match-p "2 files, indexing no" (quarry--status dir)))))))

;;;; Completion table, style, finder

(defconst quarry-test--files
  '("src/main.rs" "src/lib.rs" "README.md" "docs/ünï/größe.txt" "a/b/foo_bar.el" "foobar.el")
  "Files of the completion test tree.")

(defmacro quarry-test--with-index (var &rest body)
  "Run BODY with VAR bound to an indexed temp tree."
  (declare (indent 1))
  `(quarry-test--with-roots ((,var quarry-test--files))
     (emrs-call-sync (quarry--rec-instance (quarry--ensure ,var)) '(:rescan) 10)
     ,@body))

(defun quarry-test--faces-at (string &optional face)
  "Return the indices of STRING that carry FACE.
Without FACE, any face of `quarry-match-faces'."
  (cl-loop for i below (length string)
           for faces = (ensure-list (get-text-property i 'face string))
           when (if face (memq face faces)
                  (seq-intersection faces quarry-match-faces))
           collect i))

(ert-deftest quarry-test-table-basics ()
  (quarry-test--with-index dir
    (let ((table (quarry--table dir)))
      (should (equal (funcall table "" nil 'metadata)
                     '(metadata (category . multi-category)
                                (display-sort-function . identity)
                                (cycle-sort-function . identity))))
      (should (equal (funcall table "main" nil t) '("src/main.rs")))
      (should (equal (funcall table "rs$" nil t) (quote ("src/lib.rs" "src/main.rs"))))
      (should (equal (funcall table "" (lambda (p) (string-suffix-p ".md" p)) t)
                     '("README.md")))
      (should (equal (funcall table "" nil t)
                     (plist-get (quarry-query dir "" 200) :paths)))
      ;; try-completion
      (should (eq (funcall table "src/main.rs" nil nil) t))
      (should (equal (funcall table "main" nil nil) "src/main.rs"))
      (should (equal (funcall table "rs$" nil nil) "rs$"))
      (should (null (funcall table "zzzzqq" nil nil)))
      ;; test-completion
      (should (funcall table "src/main.rs" nil 'lambda))
      (should-not (funcall table "main" nil 'lambda))
      (should-not (funcall table "src/main.rs"
                           (lambda (_) nil) 'lambda))
      ;; boundaries
      (should (null (funcall table "a/b" nil '(boundaries . "c")))))))

(ert-deftest quarry-test-table-limit ()
  (quarry-test--with-index dir
    (let ((quarry-limit 2))
      (should (= (length (funcall (quarry--table dir) "" nil t)) 2)))))

(ert-deftest quarry-test-style-keeps-rust-order ()
  (quarry-test--with-index dir
    (let* ((completion-styles '(quarry))
           ;; The table's category has its own default styles.
           (completion-category-overrides '((multi-category (styles quarry))))
           (table (quarry--table dir))
           (expected (plist-get (quarry-query dir "foobar" 200) :paths))
           (all (completion-all-completions "foobar" table nil 6)))
      ;; The nucleo order differs from the alphabetical one here.
      (should (cdr expected))
      (should-not (equal expected (sort (copy-sequence expected) #'string<)))
      (should (equal (cl-loop for c on all while (consp c) collect (car c))
                     expected))
      (should (= (cdr (last all)) 0))
      (should (null (completion-all-completions "zzzzqq" table nil 6)))
      (should (equal (completion-try-completion "main" table nil 4)
                     '("src/main.rs" . 11)))
      (should (equal (completion-try-completion "rs$" table nil 3) '("rs$" . 3)))
      (should (eq (completion-try-completion "src/main.rs" table nil 11) t))
      (should (null (completion-try-completion "zzzzqq" table nil 6))))))

(ert-deftest quarry-test-highlighting ()
  (quarry-test--with-index dir
    (let* ((table (quarry--table dir))
           (reply (quarry-query dir "main" 10 t))
           (paths (funcall table "main" nil t)))
      (should (equal (quarry-test--faces-at (car paths))
                     (car (plist-get reply :positions))))
      (should (equal (quarry-test--faces-at (car paths)) '(4 5 6 7)))
      ;; Non-ASCII: indices are characters.
      (let* ((p (car (funcall table "größe" nil t)))
             (pos (car (plist-get (quarry-query dir "größe" 10 t) :positions))))
        (should (equal p "docs/ünï/größe.txt"))
        (should (equal (quarry-test--faces-at p) pos))
        (should (equal (mapcar (lambda (i) (aref p i)) pos)
                       (string-to-list "größe"))))
      ;; Cached originals are not mutated: a repeated call is identical and
      ;; highlighting off yields plain strings from the same cache epoch.
      (should (equal-including-properties (funcall table "main" nil t) paths))
      (let ((quarry-highlight nil))
        (should (null (quarry-test--faces-at
                       (car (funcall table "main" nil t))))))
      ;; One face per term, in turn; negated terms get none.
      (let ((p (car (funcall table "'rs !zz 'ai 'c 'm 'n" nil t))))
        (should (equal p "src/main.rs"))
        ;; The fifth term, n, wraps around to the first face.
        (should (equal (quarry-test--faces-at p 'quarry-match-0) '(7 9 10)))
        (should (equal (quarry-test--faces-at p 'quarry-match-1) '(5 6)))
        (should (equal (quarry-test--faces-at p 'quarry-match-2) '(2)))
        (should (equal (quarry-test--faces-at p 'quarry-match-3) '(4))))
      (let ((quarry-match-faces '(completions-common-part)))
        (should (equal (quarry-test--faces-at
                        (car (funcall table "ai rs" nil t)) 'completions-common-part)
                       '(5 6 9 10))))
      (should (equal (quarry-test--faces-at
                      (car (funcall table "main" nil t)))
                     '(4 5 6 7)))
      (should-not (get-text-property 0 'face (car (plist-get (quarry-query dir "main" 10) :paths))))
      ;; A UI that adds properties in place does not corrupt the cache,
      ;; with highlighting and without.
      (let ((str (car (funcall table "main" nil t))))
        (put-text-property 0 (length str) 'face 'bold str)
        (should (equal (quarry-test--faces-at (car (funcall table "main" nil t)))
                       '(4 5 6 7)))
        (should-not (memq 'bold (ensure-list
                                 (get-text-property 0 'face (car (funcall table "main" nil t)))))))
      (let ((quarry-highlight nil)
            (table (quarry--table dir)))
        (let ((str (car (funcall table "main" nil t))))
          (put-text-property 0 (length str) 'face 'bold str))
        (should-not (get-text-property 0 'face (car (funcall table "main" nil t))))))))

(ert-deftest quarry-test-cache ()
  (quarry-test--with-index dir
    (let ((calls 0)
          (table (quarry--table dir))
          (rec (quarry--ensure dir)))
      (advice-add 'quarry-query :before (lambda (&rest _) (cl-incf calls))
                  '((name . quarry-test-count)))
      (unwind-protect
          (progn
            (funcall table "main" nil t)
            (funcall table "main" nil nil)
            (funcall table "main" nil 'lambda)
            (should (= calls 1))
            (funcall table "lib" nil t)
            (should (= calls 2))
            (cl-incf (quarry--rec-epoch rec))
            (funcall table "main" nil t)
            (should (= calls 3)))
        (advice-remove 'quarry-query 'quarry-test-count)))))

(ert-deftest quarry-test-cache-invalidation-synthetic ()
  (quarry-test--with-index dir
    (let ((table (quarry--table dir))
          (rec (quarry--ensure dir)))
      (should-not (funcall table "newfile" nil t))
      (write-region "" nil (expand-file-name "newfile.txt" dir) nil 'silent)
      (emrs-call-sync (quarry--rec-instance rec) '(:rescan) 10)
      (quarry--on-event rec '(:changed :added 1 :removed 0))
      (should (equal (funcall table "newfile" nil t) '("newfile.txt"))))))

(ert-deftest quarry-test-cache-invalidation-watcher ()
  :tags '(watcher)
  (quarry-test--with-roots ((dir '("a.txt")))
    (let* ((rec (quarry--ensure dir))
           (table (quarry--table dir)))
      (should (quarry-test--wait (lambda () (> (quarry--rec-epoch rec) 0))))
      (should-not (funcall table "newfile" nil t))
      (let ((epoch (quarry--rec-epoch rec)))
        (write-region "" nil (expand-file-name "newfile.txt" dir) nil 'silent)
        (unless (quarry-test--wait (lambda () (> (quarry--rec-epoch rec) epoch)))
          (ert-fail "No :changed event: this test needs a working file watcher (inotify, FSEvents or ReadDirectoryChanges)"))
        (should (equal (funcall table "newfile" nil t) '("newfile.txt")))))))

(ert-deftest quarry-test-table-timeout ()
  (let ((msgs nil)
        (table nil))
    (cl-letf (((symbol-function 'quarry--ensure)
               (lambda (_) (quarry--make-rec :root "/x/")))
              ((symbol-function 'quarry-query)
               (lambda (&rest _) (signal 'emrs-error '(timeout "slow"))))
              ((symbol-function 'message)
               (lambda (fmt &rest args) (push (apply #'format fmt args) msgs))))
      (setq table (quarry--table "/x/"))
      (should (null (funcall table "a" nil t)))
      (should (null (funcall table "ab" nil t)))
      (should (= (length msgs) 1)))))

(ert-deftest quarry-test-find-file-round-trip ()
  (quarry-test--with-index dir
    (let* ((project-find-functions (list (lambda (_) (list 'transient dir))))
           (buf nil))
      (cl-letf (((symbol-function 'project-root) (lambda (p) (cadr p))))
        (unwind-protect
            (progn
              ;; In batch mode the minibuffer would read stdin, but not
              ;; while a keyboard macro runs, so drive the command with one.
              (let ((seen nil))
                (let ((minibuffer-setup-hook minibuffer-setup-hook))
                  ;; After our own setup.
                  (add-hook 'minibuffer-setup-hook
                            (lambda ()
                              (push (list (minibuffer-prompt)
                                          (cadr (assq 'styles (assq 'multi-category
                                                                    completion-category-overrides))))
                                    seen))
                            95)
                  (execute-kbd-macro (kbd "M-x quarry-find-file RET src/main.rs RET")))
                (should (equal (car seen) (list (format "Find file in %s: "
                                                  (project-name (project-current)))
                                          'quarry))))
              (setq buf (current-buffer))
              (should (equal (buffer-file-name buf)
                             (expand-file-name "src/main.rs" dir))))
          (when buf (kill-buffer buf)))))))

(defun quarry-test--find-file-while-indexing (dir fake)
  "Run `quarry-find-file' in DIR; the first FAKE `:status' replies say
indexing with no files.  Return (FAKE-LEFT SHOWN): the fake replies
not used up when the prompt opened, and the candidates for empty input."
  (let ((project-find-functions (list (lambda (_) (list 'transient dir))))
        (call-sync (symbol-function 'quarry--call-sync))
        (left nil)
        (shown nil)
        (buf nil))
    (cl-letf (((symbol-function 'project-root) (lambda (p) (cadr p)))
              ((symbol-function 'quarry--call-sync)
               (lambda (root request)
                 (if (and (equal request '(:status)) (> fake 0))
                     (progn (cl-decf fake) '(:files 0 :indexing t))
                   (funcall call-sync root request))))
              ((symbol-function 'completing-read)
               (lambda (_prompt table &rest _)
                 (setq left fake
                       shown (all-completions "" table))
                 "a.txt")))
      (unwind-protect
          (progn
            (quarry-find-file)
            (setq buf (current-buffer))
            (list left shown))
        (when buf (kill-buffer buf))))))

(ert-deftest quarry-test-find-file-waits-for-first-page ()
  "The prompt of a new instance opens once its index has files to show.
UIs ask for the empty input once and do not refresh while indexing runs."
  (quarry-test--with-roots ((dir '("a.txt" "b.txt")))
    (pcase-let ((`(,left ,shown) (quarry-test--find-file-while-indexing dir 3)))
      (should (= left 0))
      (should (equal (sort shown #'string<) '("a.txt" "b.txt"))))))

(ert-deftest quarry-test-find-file-first-page-wait-is-capped ()
  "An index that stays empty does not hold the prompt back for long."
  (quarry-test--with-roots ((dir '("a.txt")))
    (let ((quarry--first-page-wait 0.2)
          (start (float-time)))
      (pcase-let ((`(,left ,_) (quarry-test--find-file-while-indexing dir 1000)))
        (should (> left 0))
        (should (< (- (float-time) start) 2))))))

(defun quarry-test--find-file-with-keys (dir keys)
  "Run `quarry-find-file' in project DIR typing KEYS; return the visited file."
  (let* ((project-find-functions (list (lambda (_) (list 'transient dir))))
         (buf nil))
    (cl-letf (((symbol-function 'project-root) (lambda (p) (cadr p))))
      (unwind-protect
          (progn
            (execute-kbd-macro (kbd (concat "M-x quarry-find-file RET " keys)))
            (setq buf (current-buffer))
            (buffer-file-name buf))
        (when buf (kill-buffer buf))))))

(ert-deftest quarry-test-ui-unique-match ()
  "TAB completes a unique match and RET accepts the completion."
  (quarry-test--with-index dir
    (let* ((contents nil)
           (orig (symbol-function 'completing-read))
           )
      (cl-letf (((symbol-function 'completing-read)
                 (lambda (&rest args)
                   (setq contents (apply orig args)))))
      ;; TAB completes `main' to the only candidate; RET visits it.
      (should (equal (quarry-test--find-file-with-keys dir "main TAB RET")
                     (concat dir "src/main.rs")))
      (should (equal contents "src/main.rs"))
      ;; `confirm' makes the first RET ask for confirmation and the
      ;; second accept the input as typed; `quarry-find-file' then
      ;; resolves it to the unique match instead of <root>/main.
      (setq contents nil)
      (should (equal (quarry-test--find-file-with-keys dir "main RET RET")
                     (concat dir "src/main.rs")))
      (should (equal contents "main"))
      ;; Input matching several files is visited as typed.
      (should (equal (quarry-test--find-file-with-keys dir "rs$ RET RET")
                     (concat dir "rs$")))))))

(ert-deftest quarry-test-ui-existing-file-wins ()
  "Input that names a file visits it, though it matches another one only.
In a query `$', `^', `!' and \=' are syntax: `cost$' finds `xcost'."
  (let ((dir (quarry-test--make-tree '("cost$" "xcost" "^top" "top" "src/main.rs"))))
    (unwind-protect
        (progn
          (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
          (should (equal (plist-get (quarry-query dir "cost$" 10) :paths) '("xcost")))
          (should (equal (quarry-test--find-file-with-keys dir "cost$ RET RET")
                         (concat dir "cost$")))
          (should (equal (plist-get (quarry-query dir "^top" 10) :paths) '("top")))
          (should (equal (quarry-test--find-file-with-keys dir "^top RET RET")
                         (concat dir "^top")))
          ;; A directory is no answer: `src' still visits the only match.
          (should (equal (quarry-test--find-file-with-keys dir "src RET RET")
                         (concat dir "src/main.rs"))))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-ui-space-inserts-itself ()
  "SPC separates terms in the default UI, also when one file matches."
  (quarry-test--with-index dir
    (let* ((contents nil)
           (orig (symbol-function 'completing-read)))
      (cl-letf (((symbol-function 'completing-read)
                 (lambda (&rest args)
                   (setq contents (apply orig args)))))
        (should (equal (quarry-test--find-file-with-keys dir "main SPC src RET RET")
                       (concat dir "src/main.rs")))
        (should (equal contents "main src"))))))

(ert-deftest quarry-test-ui-space-keeps-own-binding ()
  "A binding of SPC other than Emacs's word completion is kept."
  (quarry-test--with-index dir
    (let* ((minibuffer-local-must-match-map
            (make-composed-keymap
             (define-keymap "SPC" (lambda () (interactive) (insert "main")))
             minibuffer-local-must-match-map))
           (contents nil)
           (orig (symbol-function 'completing-read)))
      (cl-letf (((symbol-function 'completing-read)
                 (lambda (&rest args)
                   (setq contents (apply orig args)))))
        (quarry-test--find-file-with-keys dir "src/ SPC .rs RET")
        (should (equal contents "src/main.rs"))))))

;; A style like orderless: asks the table for all candidates of the
;; empty prefix and relies on `completion-regexp-list' to filter them.
(defun quarry-test--greedy-all (_string table pred _point)
  (let ((all (all-completions "" table pred)))
    (and all (nconc all 0))))

(defun quarry-test--greedy-try (_string _table _pred _point) nil)

(ert-deftest quarry-test-ui-no-match-shows-nothing ()
  "No match gives no candidates, whatever the user's `completion-styles'."
  (quarry-test--with-index dir
    (let* ((completion-styles-alist
            (cons '(quarry-test-greedy quarry-test--greedy-try
                                        quarry-test--greedy-all "")
                  completion-styles-alist))
           (completion-styles '(quarry-test-greedy))
           (seen nil)
           (map (define-keymap
                  "C-c t" (lambda ()
                            (interactive)
                            (let ((s (minibuffer-contents)))
                              (push (list s completion-styles
                                          (completion-all-completions
                                           s minibuffer-completion-table
                                           minibuffer-completion-predicate
                                           (length s)))
                                    seen)))))
           (minibuffer-setup-hook minibuffer-setup-hook))
      (add-hook 'minibuffer-setup-hook
                (lambda () (use-local-map (make-composed-keymap map (current-local-map))))
                90)
      (quarry-test--find-file-with-keys dir "zzzqqq C-c t DEL DEL DEL DEL DEL DEL main C-c t RET")
      (should (equal (nth 1 seen) '("zzzqqq" (quarry) nil)))
      (should (equal (car (nth 0 seen)) "main"))
      (should (equal (car (nth 2 (nth 0 seen))) "src/main.rs"))
      ;; Other prompts keep the user's styles.
      (should (equal completion-styles '(quarry-test-greedy))))))

(defvar icomplete-overlay)

(defun quarry-test--fido-shows (dir keys)
  "Run `quarry-find-file' in DIR typing KEYS with fido-mode.
Return (FILE STYLES SHOWN ERRORS): the visited file, the styles of the
prompt, an alist from each input to the text icomplete showed for it, a
later one for the same input first, and the errors logged for hooks."
  (let ((styles nil) (shown nil) (file nil)
        (fido fido-mode)
        (minibuffer-setup-hook minibuffer-setup-hook)
        (start (with-current-buffer (messages-buffer) (point-max-marker))))
    (unwind-protect
        (progn
          (fido-mode 1)
          ;; fido skips its setup while a keyboard macro runs.
          (cl-letf (((symbol-function 'icomplete-simple-completing-p) (lambda () t)))
            (add-hook 'minibuffer-setup-hook
                      (lambda ()
                        (setq styles completion-styles)
                        (add-hook 'post-command-hook
                                  (lambda ()
                                    (push (cons (minibuffer-contents-no-properties)
                                                (substring-no-properties
                                                 (or (overlay-get icomplete-overlay
                                                                  'after-string)
                                                     "")))
                                          shown))
                                  95 t))
                      95)
            (setq file (quarry-test--find-file-with-keys dir keys))))
      (fido-mode (if fido 1 -1)))
    (list file styles shown
          (with-current-buffer (messages-buffer)
            (save-excursion
              (goto-char start)
              (let ((errors nil))
                (while (re-search-forward "^Error in .*-hook.*" nil t)
                  (push (match-string 0) errors))
                errors))))))

(ert-deftest quarry-test-ui-fido-keeps-quarry-style ()
  "fido-mode's setup does not replace the quarry style."
  (quarry-test--with-index dir
    (pcase-let ((`(,_ ,styles ,_ ,errors)
                 (quarry-test--fido-shows dir "src/main.rs RET")))
      (should (equal styles '(quarry)))
      (should-not errors))))

(ert-deftest quarry-test-ui-fido-single-match ()
  "fido shows the only match, and goes on showing matches after it.
For it, icomplete completes the input against the list of matches."
  (quarry-test--with-index dir
    (pcase-let ((`(,file ,_ ,shown ,errors)
                 (quarry-test--fido-shows dir "main DEL DEL DEL DEL rs$ DEL DEL DEL main RET")))
      (should-not errors)
      (should (equal (cdr (assoc "main" shown)) "[src/main.rs] [Matched]"))
      (should (string-match-p "src/lib\\.rs.*src/main\\.rs" (cdr (assoc "rs$" shown))))
      (should (equal file (concat dir "src/main.rs"))))))

(ert-deftest quarry-test-style-other-tables ()
  "The style completes with tables that are no functions, or not quarry's."
  (let* ((completion-styles '(quarry))
         (words '("bar" "foobar" "foobaz"))
         (symbols (obarray-make))
         (hash (make-hash-table :test #'equal)))
    (dolist (word words)
      (intern word symbols)
      (puthash word t hash))
    (dolist (table (list words (mapcar #'list words) symbols hash
                         (completion-table-dynamic (lambda (_) words))))
      (should (equal (completion-try-completion "f" table nil 1) '("fooba" . 5)))
      (should (equal (completion-try-completion "b" table nil 1) '("bar" . 3)))
      (should (eq (completion-try-completion "bar" table nil 3) t))
      (should-not (completion-try-completion "x" table nil 1))
      (let ((all (completion-all-completions "f" table nil 1)))
        (should (= (cdr (last all)) 0))
        (setcdr (last all) nil)
        (should (equal (sort all #'string<) '("foobar" "foobaz"))))
      (should-not (completion-all-completions "x" table nil 1)))
    ;; The table itself is left alone.
    (should (equal words '("bar" "foobar" "foobaz")))
    ;; A table with boundaries returns the last part only.
    (let* ((dir (quarry-test--make-tree '("sub/one.txt" "sub/other.txt")))
           (input (concat dir "sub/o")))
      (unwind-protect
          (let ((all (completion-all-completions
                      input #'completion-file-name-table nil (length input))))
            (should (= (cdr (last all)) (length (concat dir "sub/"))))
            (setcdr (last all) nil)
            (should (equal (sort all #'string<) '("one.txt" "other.txt"))))
        (delete-directory dir t)))))

(ert-deftest quarry-test-style-completes-its-own-matches ()
  "A list of matches for the input gives what the table gives."
  (quarry-test--with-index dir
    (let ((completion-styles '(quarry))
          (completion-category-overrides '((multi-category (styles quarry))))
          (table (quarry--table dir)))
      (dolist (input '("main" "rs$" "src/main.rs"))
        (let ((matches (completion-all-completions input table nil (length input))))
          (setcdr (last matches) nil)
          (should (equal (completion-try-completion input matches nil (length input))
                         (completion-try-completion input table nil (length input))))
          (should (equal (completion-all-completions input matches nil (length input))
                         (append matches 0)))
          ;; They are matches for that input only.
          (should-not (completion-try-completion "zzz" matches nil 3)))))))

(defun quarry-test--nested-prompt-overrides (dir)
  "Return the category overrides in our prompt and in one opened from it.
The prompt is that of `quarry-find-file' in DIR."
  (let* ((minibuffer-setup-hook minibuffer-setup-hook)
         (enable-recursive-minibuffers t)
         (seen nil)
         (map (define-keymap
                "C-c n" (lambda ()
                          (interactive)
                          (push completion-category-overrides seen)
                          (completing-read
                           "Nested: "
                           (lambda (string pred action)
                             (if (eq action 'metadata)
                                 '(metadata (category . multi-category))
                               (complete-with-action action '("one" "two") string pred))))))))
    (add-hook 'minibuffer-setup-hook
              (lambda ()
                (use-local-map (make-composed-keymap map (current-local-map)))
                (when (equal (minibuffer-prompt) "Nested: ")
                  (push completion-category-overrides seen)))
              95)
    (should (equal (quarry-test--find-file-with-keys
                    dir "C-c n one RET src/main.rs RET")
                   (concat dir "src/main.rs")))
    (nreverse seen)))

(ert-deftest quarry-test-ui-nested-prompt-keeps-styles ()
  "A prompt opened from ours has the user's completion styles."
  (quarry-test--with-index dir
    (let* ((completion-category-overrides '((multi-category (styles basic)) (file (styles flex))))
           (user completion-category-overrides)
           (ours (cons '(multi-category (styles quarry)) user)))
      (should (equal (quarry-test--nested-prompt-overrides dir) (list ours user)))
      (should (equal completion-category-overrides user))
      ;; With fido, whose setup sets styles too.
      (let ((fido fido-mode))
        (unwind-protect
            (progn
              (fido-mode 1)
              (cl-letf (((symbol-function 'icomplete-simple-completing-p) (lambda () t)))
                (pcase-let ((`(,in-ours ,in-nested) (quarry-test--nested-prompt-overrides dir)))
                  (should (equal (assq 'multi-category in-ours)
                                 '(multi-category (styles quarry))))
                  (should-not (rassoc '((styles quarry)) in-nested)))))
          (fido-mode (if fido 1 -1)))))))

(ert-deftest quarry-test-ui-multiple-matches-keep-input ()
  (quarry-test--with-index dir
    (let ((table (quarry--table dir)))
      (should (equal (funcall table "rs$" nil nil) "rs$"))
      (should (equal (completion-try-completion "rs$" table nil 3) '("rs$" . 3))))))

(ert-deftest quarry-test-find-file-tilde-directory ()
  "An index path starting with a `~' directory stays below the root."
  (let ((dir (quarry-test--make-tree '("a.txt"))))
    (make-directory (concat dir "~/") t)
    (write-region "" nil (concat dir "~/x") nil 'silent)
    (unwind-protect
        (progn
          (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
          (let ((file (quarry-test--find-file-with-keys dir "~/x RET")))
            (should (equal file (concat dir "~/x")))
            (should (string-prefix-p dir file))))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-find-file-failed-root ()
  "A project root the service cannot index gives a `user-error'."
  (let* ((dir (quarry-test--make-tree nil))
         (missing (file-name-as-directory (expand-file-name "nope" dir)))
         (project-find-functions (list (lambda (_) (list 'transient missing)))))
    (unwind-protect
        (cl-letf (((symbol-function 'project-root) (lambda (p) (cadr p))))
          (let ((err (should-error (quarry-find-file) :type 'user-error)))
            (should (string-prefix-p "quarry: " (cadr err)))
            (should (> (length (cadr err)) (length "quarry: ")))))
      (quarry-stop-all)
      (delete-directory dir t))))

(ert-deftest quarry-test-module-not-found ()
  "The `user-error' of the installer reaches the caller; no instance is left."
  (let ((dir (quarry-test--make-tree nil)))
    (unwind-protect
        (cl-letf (((symbol-function 'emrs-install-load)
                   (lambda (&rest _) (user-error "Distinctive installer failure"))))
          (let ((err (should-error (quarry--ensure dir) :type 'user-error)))
            (should (equal (cadr err) "Distinctive installer failure")))
          (should-not (quarry--lookup dir)))
      (delete-directory dir t))))

(defconst quarry-test--file (or load-file-name buffer-file-name)
  "This file, to find the repository root.")

(defun quarry-test--root ()
  "Return the repository root, the directory above tests/ holding Cargo.toml."
  (file-name-as-directory
   (file-truename (locate-dominating-file quarry-test--file "Cargo.toml"))))

(ert-deftest quarry-test-module-versions-agree ()
  "Cargo.toml, the Version header, the constant and the loaded module agree."
  (let* ((root (quarry-test--root))
         (cargo (with-temp-buffer
                  (insert-file-contents (expand-file-name "Cargo.toml" root))
                  (goto-char (point-min))
                  (re-search-forward "^version *= *\"\\([^\"]+\\)\"")
                  (match-string 1)))
         (header (with-temp-buffer
                   (insert-file-contents (expand-file-name "lisp/quarry.el" root))
                   (lm-version)))
         (loaded (progn (quarry--load-module)
                        (plist-get (emrs-module-info 'quarry) :version))))
    (should (equal cargo header))
    (should (equal cargo quarry-module-version))
    (should (equal cargo loaded))))

(ert-deftest quarry-test-module-registration ()
  "The module is registered with the constant's version, the release URL and this checkout."
  (let ((entry (gethash 'quarry emrs-install--registry)))
    (should (equal (plist-get entry :version) quarry-module-version))
    (should (equal (plist-get entry :url)
                   "https://github.com/tohammer/emrs-quarry/releases/download"))
    (should (equal (file-name-as-directory
                    (file-truename (emrs-install--checkout 'quarry)))
                   (quarry-test--root)))))

(ert-deftest quarry-test-failed-instance-table ()
  "A table on a failed instance starts it once and reports it once."
  (let* ((dir (quarry-test--make-tree nil))
         (missing (file-name-as-directory (expand-file-name "nope" dir)))
         (starts 0) (msgs nil) (queries 0))
    (advice-add 'quarry--start :before (lambda (&rest _) (cl-incf starts))
                '((name . quarry-test-count-start)))
    (advice-add 'quarry-query :before (lambda (&rest _) (cl-incf queries))
                '((name . quarry-test-count-query)))
    (unwind-protect
        (cl-letf (((symbol-function 'message)
                   (lambda (fmt &rest args) (push (apply #'format fmt args) msgs))))
          (let ((table (quarry--table missing)))
            (dotimes (_ 4)
              (should (null (funcall table "x" nil t)))
              (should (null (funcall table "xy" nil nil))))
            (should (= starts 1))
            (should (= queries 1))
            ;; The warning of the instance's exit comes when the exit is
            ;; processed, which may be in here; in batch mode it is a
            ;; message too.
            (setq msgs (seq-filter (lambda (msg) (string-prefix-p "quarry: " msg)) msgs))
            (should (= (length msgs) 1))))
      (advice-remove 'quarry--start 'quarry-test-count-start)
      (advice-remove 'quarry-query 'quarry-test-count-query)
      (quarry-stop-all)
      (delete-directory dir t))))

(ert-deftest quarry-test-cache-instance-identity ()
  "A restarted instance does not hit the cache of the old one."
  (quarry-test--with-index dir
    (let ((calls 0)
          (table (quarry--table dir)))
      (advice-add 'quarry-query :before (lambda (&rest _) (cl-incf calls))
                  '((name . quarry-test-count)))
      (unwind-protect
          (progn
            (funcall table "main" nil t)
            (should (= calls 1))
            (let ((old (quarry--ensure dir)))
              (quarry--stop dir)
              (should (quarry-test--wait (lambda () (null (quarry--lookup dir)))))
              (let ((new (quarry--ensure dir)))
                (should-not (eq old new))
                (should-not (= (quarry--rec-id old) (quarry--rec-id new)))
                ;; Same epoch number on purpose.
                (setf (quarry--rec-epoch new) (quarry--rec-epoch old))
                (funcall table "main" nil t)
                (should (= calls 2)))))
        (advice-remove 'quarry-query 'quarry-test-count)))))

(ert-deftest quarry-test-cache-skips-indexing-replies ()
  (let ((calls 0)
        (rec (quarry--make-rec :root "/x/")))
    (cl-letf (((symbol-function 'quarry--ensure) (lambda (_) rec))
              ((symbol-function 'quarry-query)
               (lambda (&rest _)
                 (cl-incf calls)
                 (list :paths '("a") :positions nil :total 1 :indexing (< calls 3)))))
      (let ((table (quarry--table "/x/")))
        (funcall table "a" nil t)
        (funcall table "a" nil t)
        (should (= calls 2))
        ;; The third reply is complete and cached.
        (funcall table "a" nil t)
        (funcall table "a" nil t)
        (should (= calls 3))))))

(ert-deftest quarry-test-find-file-fallbacks ()
  (quarry-test--with-index dir
    (let* ((project-find-functions (list (lambda (_) (list 'transient dir))))
           (args nil))
      (cl-letf (((symbol-function 'project-root) (lambda (p) (cadr p)))
                ((symbol-function 'project-find-file)
                 (lambda (&optional a) (push (list a) args))))
        (quarry-find-file t)
        (should (equal args '((t))))
        (cl-letf (((symbol-function 'file-remote-p) (lambda (&rest _) "/ssh:x:")))
          (quarry-find-file nil))
        (should (equal args '((nil) (t))))))))

(ert-deftest quarry-test-mode-remap ()
  (let ((was quarry-mode))
    (unwind-protect
        (progn
          (quarry-mode 1)
          (should (eq (command-remapping 'project-find-file) 'quarry-find-file))
          (quarry-mode -1)
          (should-not (eq (command-remapping 'project-find-file) 'quarry-find-file)))
      (quarry-mode (if was 1 -1)))))

(ert-deftest quarry-test-mode-remap-option ()
  "The remap follows `quarry-find-file-command' without a mode restart.
`where-is' finds the key of the command it remaps to."
  (let ((was quarry-mode)
        (old-key (keymap-lookup global-map "C-x p f")))
    (unwind-protect
        (progn
          (keymap-global-set "C-x p f" #'project-find-file)
          (let ((quarry-find-file-command 'quarry-find-file))
            (quarry-mode 1)
            (should (eq (command-remapping 'project-find-file) 'quarry-find-file))
            (should (where-is-internal 'quarry-find-file))
            (setq quarry-find-file-command 'quarry-consult-find-file)
            (should (eq (command-remapping 'project-find-file)
                        'quarry-consult-find-file))
            (should (where-is-internal 'quarry-consult-find-file))
            (should-not (where-is-internal 'quarry-find-file))
            (setq quarry-find-file-command 'quarry-find-file)
            (should (eq (command-remapping 'project-find-file) 'quarry-find-file))
            (quarry-mode -1)
            ;; Set while the mode is off, the option applies when enabled.
            (setq quarry-find-file-command 'quarry-consult-find-file)
            (quarry-mode 1)
            (should (eq (command-remapping 'project-find-file)
                        'quarry-consult-find-file)))
          ;; Leaving the `let' restores the binding with the value.
          (should (eq (command-remapping 'project-find-file)
                      quarry-find-file-command)))
      (keymap-global-set "C-x p f" old-key)
      (quarry-mode (if was 1 -1)))))

;;;; project-files

(cl-defmethod project-root ((project (head quarry-test)))
  (cdr project))

(cl-defmethod project-files ((_project (head quarry-test)) &optional _dirs)
  "The next method in the tests: a marker nothing else returns."
  '("NEXT-METHOD"))

(defmacro quarry-test--counting-streams (var &rest body)
  "Run BODY with VAR counting the requests for a stream.
They are counted in the internal function that `emrs-call-stream' and
`emrs-call-stream-sync' both send with."
  (declare (indent 1))
  `(let ((,var 0)
         (orig (symbol-function 'emrs--request)))
     (cl-letf (((symbol-function 'emrs--request)
                (lambda (instance request mode &rest slots)
                  (when (eq mode 'stream) (cl-incf ,var))
                  (apply orig instance request mode slots))))
       ,@body)))

(defun quarry-test--files-tree ()
  "Create a tree with ignore rules and hidden files; return its root."
  (let ((dir (quarry-test--make-tree
              '("a.txt" "src/main.rs" "src/deep/er/x.rs" "src/skip.log"
                "build/out.o" ".hidden" "docs/.dot/note.md" "größe/ü.txt"))))
    (write-region "build/\n*.log\n" nil (expand-file-name ".gitignore" dir) nil 'silent)
    dir))

(defconst quarry-test--files-expected
  '(".gitignore" ".hidden" "a.txt" "docs/.dot/note.md" "größe/ü.txt"
    "src/deep/er/x.rs" "src/main.rs"))

(ert-deftest quarry-test-project-files-inactive ()
  (let ((dir (quarry-test--files-tree)))
    (unwind-protect
        (let ((project (cons 'quarry-test dir)))
          (quarry--ensure dir)
          (emrs-call-sync (quarry--rec-instance (quarry--lookup dir)) '(:rescan) 10)
          (quarry-test--counting-streams n
            (let ((quarry-mode nil) (quarry-provide-project-files t))
              (should (equal (project-files project) '("NEXT-METHOD"))))
            (unwind-protect
                (progn
                  (quarry-mode 1)
                  (let ((quarry-provide-project-files nil))
                    (should (equal (project-files project) '("NEXT-METHOD")))))
              (quarry-mode -1))
            (should (= n 0))))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-project-files-active ()
  (let ((dir (quarry-test--files-tree)))
    (unwind-protect
        (let ((project (cons 'quarry-test dir))
              (quarry-provide-project-files t))
          (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
          (unwind-protect
              (progn
                (quarry-mode 1)
                (let ((expected (sort (mapcar (lambda (f) (concat dir f))
                                              quarry-test--files-expected)
                                      #'string<)))
                  (should (equal (sort (project-files project) #'string<) expected))
                  ;; DIRS naming the root, in another spelling, is served too.
                  (should (equal (sort (project-files project (list (directory-file-name dir)))
                                       #'string<)
                                 expected))
                  (quarry-test--counting-streams n
                    ;; Other directories and extra DIRS go to the next method.
                    (should (equal (project-files project (list (concat dir "src/")))
                                   '("NEXT-METHOD")))
                    (should (equal (project-files project (list dir (concat dir "src/")))
                                   '("NEXT-METHOD")))
                    (should (= n 0)))))
            (quarry-mode -1)))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-project-files-stopping ()
  "While an instance is stopping, `project-files' uses the next method."
  (let ((dir (quarry-test--files-tree)))
    (unwind-protect
        (let ((quarry-provide-project-files t))
          (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
          (unwind-protect
              (progn
                (quarry-mode 1)
                (quarry--stop dir)
                (should (eq (emrs-instance-state (quarry--rec-instance (quarry--lookup dir)))
                            'stopping))
                (should (equal (project-files (cons 'quarry-test dir)) '("NEXT-METHOD")))
                ;; The same when the state changes after the applicability check.
                (cl-letf (((symbol-function 'quarry--files-applicable-p)
                           (lambda (&rest _) (quarry--lookup dir))))
                  (should (equal (project-files (cons 'quarry-test dir))
                                 '("NEXT-METHOD")))))
            (quarry-mode -1)))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-project-files-no-instance ()
  (let ((dir (quarry-test--files-tree)))
    (unwind-protect
        (let ((quarry-provide-project-files t))
          (unwind-protect
              (progn
                (quarry-mode 1)
                (quarry-test--counting-streams n
                  (should (equal (project-files (cons 'quarry-test dir))
                                 '("NEXT-METHOD")))
                  (should (= n 0))
                  (should-not (quarry--lookup dir))
                  (should (zerop (hash-table-count quarry--instances)))))
            (quarry-mode -1)))
      (delete-directory dir t))))

(ert-deftest quarry-test-project-files-not-watching ()
  "An index that is not watching can be stale: use the next method."
  (let ((dir (quarry-test--files-tree)))
    (unwind-protect
        (let ((quarry-provide-project-files t)
              (project (cons 'quarry-test dir))
              (rec (quarry--ensure dir)))
          (emrs-call-sync (quarry--rec-instance rec) '(:rescan) 10)
          (unwind-protect
              (progn
                (quarry-mode 1)
                (should-not (equal (project-files project) '("NEXT-METHOD")))
                (cl-letf (((symbol-function 'display-warning) #'ignore))
                  (quarry--on-event rec '(:watch-failed :message "limit")))
                (should (equal (project-files project) '("NEXT-METHOD"))))
            (quarry-mode -1)))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-project-files-timeout ()
  "A timeout cancels the call and falls back to the next method.
The wait reads only the module, so another process's filter does not
run inside `project-files'."
  (let ((dir (quarry-test--files-tree))
        (cancelled nil)
        (other nil)
        (filtered nil))
    (unwind-protect
        (let ((quarry-provide-project-files t)
              (quarry-files-timeout 0.2)
              (started (float-time)))
          (quarry--ensure dir)
          (unwind-protect
              (progn
                (quarry-mode 1)
                ;; A stream whose batches and end reach nobody, so the
                ;; wait can only time out.  `emrs-call-stream-sync' sends
                ;; with this internal function; the first of duplicate
                ;; keys counts.
                (cl-letf* ((send (symbol-function 'emrs--request))
                           (cancel (symbol-function 'emrs-cancel))
                           ((symbol-function 'emrs--request)
                            (lambda (instance request mode &rest slots)
                              (apply send instance request mode
                                     :on-batch #'ignore :on-end #'ignore slots)))
                           ((symbol-function 'emrs-cancel)
                            (lambda (call)
                              (push call cancelled)
                              (funcall cancel call))))
                  (setq other (make-process
                               :name "quarry-test-other" :noquery t
                               :command '("sh" "-c" "echo hi; sleep 5")
                               :filter (lambda (_proc _string) (setq filtered t))))
                  (should (equal (project-files (cons 'quarry-test dir))
                                 '("NEXT-METHOD")))
                  (should (= (length cancelled) 1))
                  ;; Its output arrived during the wait and is read only now.
                  (should-not filtered)
                  (should (quarry-test--wait (lambda () filtered) 3))
                  (should (>= (- (float-time) started) 0.2))))
            (quarry-mode -1)))
      (when other (delete-process other))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

;;;; Finding below a directory

(defun quarry-test--dir-tree ()
  "Create a project tree with an ignored directory and a symlink; return it.
`link' points to `sub'; `ignored/' is in .gitignore."
  (let ((dir (quarry-test--make-tree
              '("top.txt" "sub/a.txt" "sub/deep/b.txt" "subx/c.txt" "ignored/x.txt"))))
    (write-region "ignored/\n" nil (expand-file-name ".gitignore" dir) nil 'silent)
    (make-symbolic-link (expand-file-name "sub" dir) (expand-file-name "link" dir))
    dir))

(defun quarry-test--project-finder (root)
  "Return a `project-find-functions' entry for the project at ROOT.
It finds the project for ROOT and the directories below it, compared
as true names, and no project elsewhere."
  (let ((true (file-name-as-directory (file-truename root))))
    (lambda (dir)
      (and (string-prefix-p true (file-name-as-directory (file-truename dir)))
           (cons 'quarry-test root)))))

(defmacro quarry-test--with-dir-project (var &rest body)
  "Run BODY with VAR bound to an indexed `quarry-test--dir-tree'.
It is the current project of the directories below it, and of no others."
  (declare (indent 1))
  `(let* ((,var (quarry-test--dir-tree))
          (project-find-functions (list (quarry-test--project-finder ,var))))
     (unwind-protect
         (progn
           (emrs-call-sync (quarry--rec-instance (quarry--ensure ,var)) '(:rescan) 10)
           ,@body)
       (quarry-stop-all)
       (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
       (delete-directory ,var t))))

(defun quarry-test--stopped-p (rec)
  "Wait until the instance of REC has stopped; return non-nil if it did."
  (quarry-test--wait
   (lambda () (eq (emrs-instance-state (quarry--rec-instance rec)) 'stopped))
   3))

(ert-deftest quarry-test-dir-target-index ()
  "The root and its subdirectories with files are answered by the index."
  (quarry-test--with-dir-project dir
    (should (equal (quarry--dir-target dir) (cons dir nil)))
    (should (equal (quarry--dir-target (directory-file-name dir)) (cons dir nil)))
    (should (equal (quarry--dir-target (concat dir "sub/")) (cons dir "sub/")))
    (should (equal (quarry--dir-target (concat dir "sub/deep/")) (cons dir "sub/deep/")))
    ;; Through a symlink to a directory inside the project.
    (should (equal (quarry--dir-target (concat dir "link/")) (cons dir "sub/")))
    (should (= (hash-table-count quarry--instances) 1))))

(ert-deftest quarry-test-dir-target-one-shot ()
  "An ignored directory and one outside any project get a one-shot record."
  (quarry-test--with-dir-project dir
    (let ((outside (quarry-test--make-tree '("o.txt"))))
      (unwind-protect
          (dolist (target (list (concat dir "ignored/") outside))
            (let* ((result (quarry--dir-target target))
                   (rec (car result)))
              (unwind-protect
                  (progn
                    (should (quarry--rec-p rec))
                    (should (null (cdr result)))
                    (should (quarry--rec-one-shot rec))
                    (should-not (quarry--rec-watching rec))
                    (should (equal (quarry--rec-root rec) target))
                    (should (memq (emrs-instance-state (quarry--rec-instance rec))
                                  '(starting running)))
                    (should-not (plist-get (quarry--call-sync rec '(:status)) :watching))
                    ;; Only the project's own instance is in the table.
                    (should (= (hash-table-count quarry--instances) 1))
                    (should-not (quarry--lookup target)))
                (emrs-stop (quarry--rec-instance rec)))
              (should (quarry-test--stopped-p rec))
              ;; Its end is not recorded as a project's.
              (should-not (gethash target quarry--failures))
              (let ((err (should-error (quarry--target-rec rec) :type 'user-error)))
                (should (string-match-p "the walk of .* has ended" (cadr err))))))
        (delete-directory outside t)))))

(ert-deftest quarry-test-dir-target-ignored-directory ()
  "All files of a directory the project's ignore files hide are offered."
  (quarry-test--with-dir-project dir
    (dolist (rule '("dist/*" "dist/"))
      (make-directory (concat dir "dist/js") t)
      (write-region (concat rule "\n*.zz\n") nil (concat dir ".gitignore") nil 'silent)
      (write-region "" nil (concat dir "dist/a.txt") nil 'silent)
      (write-region "" nil (concat dir "dist/js/b.zz") nil 'silent)
      (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
      (let ((rec (car (quarry--dir-target (concat dir "dist/")))))
        (unwind-protect
            (progn
              (should (quarry--rec-one-shot rec))
              (emrs-call-sync (quarry--rec-instance rec) '(:rescan) 10)
              (should (equal (sort (all-completions "" (quarry--table rec)) #'string<)
                             '("a.txt" "js/b.zz"))))
          (when (quarry--rec-p rec)
            (emrs-stop (quarry--rec-instance rec))))))))

;; `*' with an exception for the ignore file hides everything else, so the
;; walk of the directory uses no ignore files, as grep there.
(defconst quarry-test--hiding-ignore-files
  '((".gitignore" . "*\n!.gitignore\n")
    (".gitignore" . "/*\n!.gitignore\n")
    (".gitignore" . "*\n!/.gitignore\n")
    (".ignore" . "*\n!.ignore\n"))
  "Ignore files, as (NAME . RULES), that hide everything but themselves.")

(defun quarry-test--target-files (dir &optional no-wait)
  "Return (ONE-SHOT . FILES) for finding files below DIR.
NO-WAIT is as for `quarry--dir-target'."
  (let* ((target (quarry--dir-target dir no-wait))
         (rec (and (quarry--rec-p (car target)) (car target))))
    (unwind-protect
        (progn
          (when rec
            (emrs-call-sync (quarry--rec-instance rec) '(:rescan) 10))
          (cons (and rec t)
                (sort (all-completions
                       "" (quarry--table (car target) (cdr target)))
                      #'string<)))
      (when rec
        (emrs-stop (quarry--rec-instance rec))))))

(ert-deftest quarry-test-dir-target-hidden-but-for-the-ignore-file ()
  "A directory that its ignore file hides but for itself lists everything."
  (pcase-dolist (`(,name . ,rules) quarry-test--hiding-ignore-files)
    (quarry-test--with-dir-project dir
      (make-directory (concat dir "data/js") t)
      (write-region rules nil (concat dir "data/" name) nil 'silent)
      (write-region "" nil (concat dir "data/a.txt") nil 'silent)
      (write-region "" nil (concat dir "data/js/b.txt") nil 'silent)
      (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
      (should (equal (cons rules (quarry-test--target-files (concat dir "data/")))
                     (list rules t name "a.txt" "js/b.txt"))))))

(ert-deftest quarry-test-dir-target-only-an-ignore-file ()
  "A directory that holds nothing but an ignore file still offers it.
With another file the project's index answers."
  (quarry-test--with-dir-project dir
    (make-directory (concat dir "data"))
    (write-region "*.zz\n" nil (concat dir "data/.gitignore") nil 'silent)
    (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
    (should (equal (cdr (quarry-test--target-files (concat dir "data/")))
                   '(".gitignore")))
    (write-region "" nil (concat dir "data/a.txt") nil 'silent)
    (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
    (should (equal (quarry-test--target-files (concat dir "data/"))
                   '(nil ".gitignore" "a.txt")))))

(ert-deftest quarry-test-dir-target-hiding-root ()
  "The same at the project's root, also before its first walk has ended.
The project's index itself stays as it is."
  (dolist (no-wait '(nil t))
    (let* ((dir (quarry-test--make-tree '("a.txt" "js/b.txt")))
           (project-find-functions (list (quarry-test--project-finder dir))))
      (unwind-protect
          (progn
            (write-region "*\n!.gitignore\n" nil (concat dir ".gitignore")
                          nil 'silent)
            (should (equal (quarry-test--target-files dir no-wait)
                           '(t ".gitignore" "a.txt" "js/b.txt")))
            (should (equal (all-completions "" (quarry--table dir))
                           '(".gitignore"))))
        (quarry-stop-all)
        (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
        (delete-directory dir t)))))

(ert-deftest quarry-test-dir-target-new-instance-at-root ()
  "The index of a project that has files answers, also without waiting."
  (quarry-test--with-dir-project dir
    (quarry-stop-all)
    (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
    (should (equal (quarry--dir-target dir t) (cons dir nil)))))

(defun quarry-test--waits-at-new-root-p (dir)
  "Return non-nil when a new, empty index of DIR is waited for.
That is when finding files there without waiting; the index is a fake
that is walking, and that has the ignore file alone after the wait."
  (let ((status '(:indexing t :files 0))
        (waited nil))
    (cl-letf (((symbol-function 'quarry--call-sync)
               (lambda (_target request &rest _)
                 (should (equal request '(:status)))
                 status))
              ((symbol-function 'quarry-query)
               (lambda (&rest _) '(:total 1 :paths (".gitignore"))))
              ((symbol-function 'quarry--await-first-page)
               (lambda (target)
                 (should (equal target dir))
                 (setq waited t
                       status '(:indexing nil :files 1)))))
      ;; The index answers unless the wait has shown that it is hidden.
      (should (eq (quarry--index-serves-p dir "" t) (not waited)))
      waited)))

(ert-deftest quarry-test-dir-target-waits-only-for-a-hidden-root ()
  "Without waiting, only ignore files that may hide the root are waited for."
  (let ((dir (quarry-test--make-tree '("a.txt"))))
    (unwind-protect
        (progn
          (should-not (quarry-test--waits-at-new-root-p dir))
          (dolist (name '(".gitignore" ".ignore"))
            (let ((file (concat dir name))
                  (coding-system-for-write 'no-conversion))
              (pcase-dolist
                  (`(,waits . ,rules)
                   `((t "*" "*\n" "/*\n" "**\n" "/**\n" "**/*\n" "*\n!.gitignore\n"
                        "*.o\n* \t\n" "*\r\n!.gitignore\r\n" "# all\r\n/*\r\n"
                        "\xef\xbb\xbf*\n" "\xff\n*\n")
                     (nil "" "\n" "/\n" "*.o\n/build/\n" "#*\n# *\n" " *\n" "!*\n"
                          "*/\n" "\\*\n" "a*\n*a\n" "dist/*\n" "* a\n"
                          ;; Beyond the part that is read.
                          ,(concat (make-string 100000 ?a) "\n*\n"))))
                (dolist (text rules)
                  (write-region text nil file nil 'silent)
                  (should (equal (list name text (quarry-test--waits-at-new-root-p dir))
                                 (list name text waits)))))
              (delete-file file)
              ;; What cannot be read is no error.
              (make-directory file)
              (should-not (quarry-test--waits-at-new-root-p dir))
              (delete-directory file)
              (make-symbolic-link "not-there" file)
              (should-not (quarry-test--waits-at-new-root-p dir))
              (delete-file file)
              (unless (zerop (user-uid))
                (write-region "*\n" nil file nil 'silent)
                (set-file-modes file 0)
                (should-not (quarry-test--waits-at-new-root-p dir))
                (delete-file file)))))
      (delete-directory dir t))))

(ert-deftest quarry-test-dir-target-indexing-without-files ()
  "A probe with :indexing t but no files below the directory gets a one-shot record."
  (quarry-test--with-dir-project dir
    (let ((result nil))
      (cl-letf* ((orig (symbol-function 'quarry-query))
                 ((symbol-function 'quarry-query)
                  (lambda (root text limit exact &optional rel)
                    (if rel
                        '(:paths nil :total 0 :indexing t)
                      (funcall orig root text limit exact)))))
        (setq result (quarry--dir-target (concat dir "ignored/"))))
      (unwind-protect
          (progn
            (should (quarry--rec-p (car result)))
            (should (null (cdr result)))
            (should (quarry--rec-one-shot (car result))))
        (when (quarry--rec-p (car result))
          (emrs-stop (quarry--rec-instance (car result))))))))

(ert-deftest quarry-test-dir-target-prepare-failure-stops-one-shot ()
  "A one-shot instance is stopped when preparing it signals an error or quit."
  (let ((outside (quarry-test--make-tree '("o.txt")))
        (project-find-functions nil))
    (unwind-protect
        (dolist (condition '((user-error "Boom") (quit)))
          (let ((started nil))
            (cl-letf (((symbol-function 'quarry--prepare)
                       (lambda (&rest _) (signal (car condition) (cdr condition)))))
              (advice-add 'quarry--start :filter-return
                          (lambda (rec) (push rec started) rec)
                          '((name . quarry-test-capture)))
              (unwind-protect
                  (should (equal (condition-case err
                                     (quarry--dir-target outside)
                                   ((error quit) err))
                                 condition))
                (advice-remove 'quarry--start 'quarry-test-capture)))
            (should (= (length started) 1))
            (should (quarry-test--stopped-p (car started)))))
      (delete-directory outside t))))

(defun quarry-test--find-in-directory-with-keys (dir keys)
  "Run `quarry-find-file-in-directory' in DIR typing KEYS.
Return the visited file and kill its buffer."
  (let ((buf nil))
    (unwind-protect
        ;; The command loop runs each command in the selected window's
        ;; buffer, so that is where DIR must be `default-directory'.
        (progn
          (with-current-buffer (window-buffer)
            (let ((default-directory dir))
              (execute-kbd-macro
               (kbd (concat "M-x quarry-find-file-in-directory RET " keys)))))
          (setq buf (window-buffer))
          (buffer-file-name buf))
      (when (and buf (buffer-file-name buf))
        (kill-buffer buf)))))

(ert-deftest quarry-test-find-file-in-directory-index ()
  "A subdirectory of the project: candidates relative to it, visited below it."
  (quarry-test--with-dir-project dir
    (let* ((sub (concat dir "sub/"))
           (orig (symbol-function 'completing-read))
           (seen nil))
      (cl-letf (((symbol-function 'completing-read)
                 (lambda (prompt table &rest args)
                   ;; M-x reads with `completing-read' too.
                   (when (string-prefix-p "Find file in " prompt)
                     (push (list prompt (sort (all-completions "" table) #'string<))
                           seen))
                   (apply orig prompt table args))))
        (should (equal (quarry-test--find-in-directory-with-keys sub "deep/b.txt RET")
                       (concat sub "deep/b.txt")))
        (should (equal (car seen)
                       (list (format "Find file in %s: " (abbreviate-file-name sub))
                             '("a.txt" "deep/b.txt"))))
        ;; Input that completes to exactly one candidate visits it.
        (should (equal (quarry-test--find-in-directory-with-keys sub "deep RET RET")
                       (concat sub "deep/b.txt")))
        ;; No one-shot instance was needed.
        (should (= (hash-table-count quarry--instances) 1))))))

(defun quarry-test--find-in-directory-one-shot (dir reply)
  "Run `quarry-find-file-in-directory' on DIR outside any project.
The prompt calls REPLY with the candidates of the empty input and
returns what it returns.  Return (REC STATE SHOWN RESULT): the one-shot
record, its instance's state during the prompt, the candidates and the
visited file name, or the error the command signalled."
  (let ((rec nil) (state nil) (shown nil) (result nil))
    (cl-letf (((symbol-function 'completing-read)
               (lambda (_prompt table &rest _)
                 (setq state (emrs-instance-state (quarry--rec-instance rec))
                       shown (sort (all-completions "" table) #'string<))
                 (funcall reply shown))))
      (advice-add 'quarry--dir-target :filter-return
                  (lambda (target) (setq rec (car target)) target)
                  '((name . quarry-test-capture)))
      (unwind-protect
          (setq result
                (condition-case err
                    (progn (quarry-find-file-in-directory dir)
                           (prog1 (buffer-file-name)
                             (kill-buffer)))
                  ((error quit) err)))
        (advice-remove 'quarry--dir-target 'quarry-test-capture)))
    (list rec state shown result)))

(ert-deftest quarry-test-find-file-in-directory-one-shot ()
  "A one-shot instance runs during the prompt and is stopped after it."
  (let ((dir (quarry-test--make-tree '("o1.txt" "d/o2.txt")))
        (project-find-functions nil))
    (unwind-protect
        (pcase-dolist (`(,reply ,expected)
                       `((,(lambda (_) "d/o2.txt") ,(concat dir "d/o2.txt"))
                         (,(lambda (_) (signal 'quit nil)) (quit))
                         (,(lambda (_) (error "Boom")) (error "Boom"))))
          (pcase-let ((`(,rec ,state ,shown ,result)
                       (quarry-test--find-in-directory-one-shot dir reply)))
            (should (quarry--rec-one-shot rec))
            (should (eq state 'running))
            (should (equal shown '("d/o2.txt" "o1.txt")))
            (should (equal result expected))
            (should (quarry-test--stopped-p rec))
            (should (zerop (hash-table-count quarry--instances)))))
      (quarry-stop-all)
      (delete-directory dir t))))

(ert-deftest quarry-test-find-file-in-directory-refused ()
  "Remote and missing directories are refused before any instance starts."
  (let ((dir (quarry-test--make-tree '("file")))
        (count (hash-table-count quarry--instances))
        (starts 0))
    (advice-add 'emrs-start :before (lambda (&rest _) (cl-incf starts))
                '((name . quarry-test-count-start)))
    (unwind-protect
        (progn
          (let ((err (should-error (quarry-find-file-in-directory
                                    "/ssh:quarry-test-host:/tmp/")
                                   :type 'user-error)))
            (should (equal (cadr err) "quarry finds files in local directories only: /ssh:quarry-test-host:/tmp/")))
          (let ((err (should-error (quarry-find-file-in-directory (concat dir "nope"))
                                   :type 'user-error)))
            (should (string-match-p (regexp-quote (concat dir "nope")) (cadr err))))
          (let ((err (should-error (quarry-find-file-in-directory (concat dir "file"))
                                   :type 'user-error)))
            (should (string-match-p "Not a directory" (cadr err)))
            (should (string-match-p (regexp-quote (concat dir "file")) (cadr err))))
          (should (= starts 0))
          (should (= (hash-table-count quarry--instances) count)))
      (advice-remove 'emrs-start 'quarry-test-count-start)
      (delete-directory dir t))))

(ert-deftest quarry-test-find-file-in-directory-prefix-argument ()
  "With a prefix argument the command asks for the directory and uses it."
  (let ((dir (quarry-test--make-tree '("o1.txt")))
        (project-find-functions nil)
        (asked nil) (visited nil) (prompt nil))
    (unwind-protect
        (cl-letf (((symbol-function 'read-directory-name)
                   (lambda (&rest _) (setq asked t) dir))
                  ((symbol-function 'completing-read)
                   (lambda (p &rest _) (setq prompt p) "o1.txt"))
                  ((symbol-function 'find-file)
                   (lambda (file &rest _) (setq visited file))))
          (let ((current-prefix-arg '(4)))
            (call-interactively #'quarry-find-file-in-directory))
          (should asked)
          (should (equal prompt (format "Find file in %s: " (abbreviate-file-name dir))))
          (should (equal visited (concat dir "o1.txt"))))
      (quarry-stop-all)
      (delete-directory dir t))))

;;;; What embark and marginalia take a candidate for

(defun quarry-test--acted-file (category candidate)
  "Return the file embark acts on for CANDIDATE of CATEGORY.
This does what the transformers of embark do in the minibuffer, for the
categories a file prompt can have: a `multi-category' candidate names
its file in a text property, a `project-file' is expanded against the
root of the current project, any other one against `default-directory'."
  (file-name-unquote
   (pcase category
     ('multi-category
      (pcase (get-text-property 0 'multi-category candidate)
        (`(file . ,file) (substitute-in-file-name file))
        (_ (ert-fail (list "No file on the candidate" candidate)))))
     ('project-file
      (expand-file-name candidate (if-let* ((project (project-current)))
                                      (project-root project)
                                    default-directory)))
     (_ (expand-file-name (substitute-in-file-name candidate))))))

(defun quarry-test--acted-files (command dir)
  "Run the plain file COMMAND in DIR and return what embark acts on.
That is an alist from each candidate of the empty input to the pair of
the file embark acts on and the file the command visits for it."
  (let ((acted nil) (visited nil) (names nil))
    (cl-letf (((symbol-function 'completing-read)
               (lambda (_prompt table &rest _)
                 (let ((category (completion-metadata-get
                                  (completion-metadata "" table nil) 'category)))
                   (unless names
                     (setq names (all-completions "" table)
                           acted (mapcar (lambda (c)
                                           (quarry-test--acted-file category c))
                                         names))))
                 (substring-no-properties (nth (length visited) names))))
              ((symbol-function 'find-file)
               (lambda (file &rest _) (push file visited))))
      (let ((default-directory dir))
        (funcall command)
        (while (< (length visited) (length names))
          (funcall command))))
    (cl-mapcar #'list (mapcar #'substring-no-properties names)
               acted (reverse visited))))

(defun quarry-test--check-acted-files (command dir expected)
  "Check that embark acts on the file COMMAND visits, for each file of DIR.
EXPECTED lists the candidates, sorted."
  (let ((result (quarry-test--acted-files command dir)))
    (should (equal (sort (mapcar #'car result) #'string<) expected))
    (pcase-dolist (`(,name ,acted ,visited) result)
      (should (equal (list name visited) (list name (concat dir name))))
      (should (equal (list name acted) (list name visited))))))

(defun quarry-test--same-names-tree ()
  "Create a tree whose `sub/' repeats names of the root; return the root.
Some names are special in a file name prompt: `~' starts over at the
home directory, `$HOME' is a variable."
  (let ((dir (quarry-test--make-tree '("README.md" "sub/README.md" "sub/b.txt"))))
    (dolist (sub '("" "sub/"))
      (make-directory (concat dir sub "~") t)
      (write-region "" nil (concat dir sub "~/x") nil 'silent)
      (write-region "" nil (concat dir sub "cost$HOME") nil 'silent))
    dir))

(ert-deftest quarry-test-embark-target-is-visited-file ()
  "embark acts on the file RET visits, in both commands and any directory."
  (let* ((dir (quarry-test--same-names-tree))
         (in-sub '("README.md" "b.txt" "cost$HOME" "~/x"))
         (project-find-functions (list (quarry-test--project-finder dir))))
    (unwind-protect
        (progn
          (emrs-call-sync (quarry--rec-instance (quarry--ensure dir)) '(:rescan) 10)
          ;; From the project's index.
          (quarry-test--check-acted-files
           #'quarry-find-file-in-directory (concat dir "sub/") in-sub)
          ;; The whole project.
          (quarry-test--check-acted-files
           #'quarry-find-file dir
           '("README.md" "cost$HOME" "sub/README.md" "sub/b.txt"
             "sub/cost$HOME" "sub/~/x" "~/x"))
          ;; From a one-shot walk, outside any project.
          (let ((project-find-functions nil))
            (quarry-test--check-acted-files
             #'quarry-find-file-in-directory (concat dir "sub/") in-sub)))
      (quarry-stop-all)
      (quarry-test--wait (lambda () (zerop (hash-table-count quarry--instances))) 3)
      (delete-directory dir t))))

(ert-deftest quarry-test-prompt-directory ()
  "The prompt's `default-directory' is the one the candidates are relative to.
embark runs its default action, the command itself, from there."
  (quarry-test--with-dir-project dir
    (let ((seen nil))
      (cl-letf (((symbol-function 'completing-read)
                 (lambda (&rest _) (push default-directory seen) "a.txt"))
                ((symbol-function 'read-directory-name)
                 (lambda (&rest _) (concat dir "sub/")))
                ((symbol-function 'find-file) #'ignore))
        (let ((default-directory temporary-file-directory)
              (current-prefix-arg '(4)))
          (call-interactively #'quarry-find-file-in-directory))
        (let ((default-directory (concat dir "sub/deep/")))
          (quarry-find-file)))
      (should (equal seen (list dir (concat dir "sub/")))))))

(ert-deftest quarry-test-core-loads-alone ()
  "quarry-core.el loads without quarry.el and defines `quarry--load-module'."
  (let* ((emacs (expand-file-name invocation-name invocation-directory))
         (lisp (file-name-directory (locate-library "quarry-core")))
         (emrs (file-name-directory (locate-library "emrs")))
         (out (generate-new-buffer " *quarry-core-alone*")))
    (unwind-protect
        (let ((status (call-process
                       emacs nil out nil "--batch" "-Q"
                       "-L" lisp "-L" emrs
                       "--eval"
                       (concat "(progn (require 'quarry-core)"
                               " (kill-emacs (if (and (not (featurep 'quarry))"
                               " (fboundp 'quarry--load-module)) 0 1)))"))))
          (should (equal (list status (with-current-buffer out (buffer-string)))
                         (list 0 (with-current-buffer out (buffer-string))))))
      (kill-buffer out))))

(provide 'quarry-tests)
;;; quarry-tests.el ends here
