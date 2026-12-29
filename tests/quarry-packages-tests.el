;;; quarry-packages-tests.el --- quarry with embark, marginalia, vertico  -*- lexical-binding: t; -*-

;;; Commentary:

;; Run with tests/run-ert.sh, which loads the other test files first;
;; their helpers are used here.  These tests drive real prompts with the
;; real embark, marginalia and vertico.  Each test is skipped when a
;; package it needs is not on `load-path' (see QUARRY_TEST_LOAD_PATH in
;; run-ert.sh).  The tests that imitate embark stay in the other files,
;; for the runs without these packages.

;;; Code:

(require 'ert)
(require 'quarry-tests)
(require 'quarry-consult-tests)
(require 'quarry-consult-grep-tests)
(require 'embark nil t)
(require 'embark-consult nil t)
(require 'marginalia nil t)
(require 'vertico nil t)

(declare-function embark-act "embark" (&optional arg))
(declare-function embark-dwim "embark" (&optional arg))
(declare-function embark-export "embark" ())
(declare-function embark-collect "embark" ())
(declare-function marginalia-mode "marginalia" (&optional arg))
(declare-function vertico-mode "vertico" (&optional arg))

(defvar embark-file-map)
(defvar embark-indicators)
(defvar embark-quit-after-action)
(defvar vertico-mode)
(defvar vertico-sort-function)
(defvar marginalia-mode)

;;;; Prompts

(defmacro quarry-test-packages--with-mode (mode &rest body)
  "Run BODY with the global minor MODE on, then restore its state."
  (declare (indent 1))
  `(let ((was (and (boundp ',mode) ,mode)))
     (,mode 1)
     (unwind-protect (progn ,@body)
       (unless was (,mode -1)))))

(defun quarry-test-packages--backwards (candidates)
  "Sort CANDIDATES backwards by the alphabet."
  (sort candidates (lambda (a b) (string> a b))))

(defmacro quarry-test-packages--with-vertico (&rest body)
  "Run BODY with `vertico-mode' on and a sort function of the user.
vertico sorts with it unless the prompt asks for no sorting.  The order
is not that of quarry's ranking.  Without one vertico would sort nothing
here: its default comes from its autoloads, which the load path of the
tests does not run."
  (declare (indent 0))
  `(let ((vertico-sort-function #'quarry-test-packages--backwards))
     (quarry-test-packages--with-mode vertico-mode
       ,@body)))

(defvar quarry-test-packages--failure nil
  "Why a command in a prompt gave up, or nil.")

(defun quarry-test-packages--command (function)
  "Return a command that calls FUNCTION.
An error in a keyboard macro would leave batch Emacs reading the
terminal, so it is recorded and the prompt is aborted."
  (lambda ()
    (interactive)
    (condition-case err
        (funcall function)
      (error
       (setq quarry-test-packages--failure (format "In the prompt: %S" err))
       (abort-recursive-edit)))))

(defun quarry-test-packages--await (count)
  "Return a command that waits for COUNT candidates in the prompt."
  (quarry-test-packages--command
   (lambda ()
     (unless (quarry-test--wait
              (lambda ()
                (= (length (all-completions "" minibuffer-completion-table))
                   count)))
       (error "Candidates are %S, not %d"
              (all-completions "" minibuffer-completion-table) count)))))

(defun quarry-test-packages--await-shown (count)
  "Return a command that waits until the prompt shows COUNT lines or more.
Type it after `quarry-test-packages--await': vertico draws after each
command, and again from a timer when consult's candidates arrive."
  (quarry-test-packages--command
   (lambda ()
     (unless (quarry-test--wait
              (lambda () (>= (length (quarry-test-packages--shown-lines)) count)))
       (error "Shown are %S, not %d lines"
              (quarry-test-packages--shown-lines) count)))))

(defun quarry-test-packages--run (command directory keys bindings &optional prefix)
  "Run COMMAND in DIRECTORY and type KEYS in its prompt.
PREFIX is typed before the command.
BINDINGS is an alist from a key to a command or to a function to call;
they override the keys of the prompt.  A prompt that KEYS leave with
\\`C-g' is no failure.  Return `quarry-test-packages--location'."
  (let ((map (make-sparse-keymap))
        (minibuffer-setup-hook minibuffer-setup-hook))
    (pcase-dolist (`(,key . ,function) bindings)
      (keymap-set map key (if (commandp function)
                              function
                            (quarry-test-packages--command function))))
    (add-hook 'minibuffer-setup-hook
              (lambda ()
                (use-local-map (make-composed-keymap map (current-local-map))))
              95)
    (setq quarry-test-packages--failure nil)
    (save-window-excursion
      (let ((buffer (generate-new-buffer "*quarry-packages*")))
        (unwind-protect
            (progn
              (switch-to-buffer buffer)
              (setq default-directory directory)
              (condition-case nil
                  (execute-kbd-macro
                   (kbd (concat prefix "M-x " (symbol-name command)
                                 " RET " keys)))
                (quit nil))
              ;; What embark runs after the prompt is left, also from a
              ;; timer, must run before the test goes on.
              (accept-process-output nil 0.05)
              (when quarry-test-packages--failure
                (ert-fail quarry-test-packages--failure))
              (quarry-test-packages--location))
          (kill-buffer buffer))))))

(defun quarry-test-packages--location ()
  "Return (FILE LINE) of the selected window's buffer and kill the buffer.
Return nil, and keep the buffer, when it visits no file."
  (let* ((buffer (window-buffer))
         (file (buffer-file-name buffer)))
    (when file
      (prog1 (list file (with-current-buffer buffer
                          (line-number-at-pos (window-point))))
        (kill-buffer buffer)))))

;;;; The tree

(defconst quarry-test-packages--sizes
  '(("README.md" . 7) ("sub/README.md" . 4096) ("sub/b.txt" . 2048))
  "Sizes of files of `quarry-test--same-names-tree', to tell them apart.")

(defmacro quarry-test-packages--with-tree (var &rest body)
  "Run BODY with VAR bound to an indexed `quarry-test--same-names-tree'.
It is the current project of the directories below it."
  (declare (indent 1))
  `(let* ((,var (quarry-test--same-names-tree))
          (project-find-functions (list (quarry-test--project-finder ,var)))
          (consult-async-split-style 'perl)
          (quarry-consult-input-debounce 0.01)
          (quarry-consult-input-throttle 0.01))
     (unwind-protect
         (progn
           (pcase-dolist (`(,file . ,size) quarry-test-packages--sizes)
             (write-region (make-string size ?x) nil (concat ,var file)
                           nil 'silent))
           (emrs-call-sync (quarry--rec-instance (quarry--ensure ,var))
                           '(:rescan) 10)
           ,@body)
       (quarry-stop-all)
       (quarry-test--wait
        (lambda () (zerop (hash-table-count quarry--instances))) 3)
       (delete-directory ,var t))))

(defconst quarry-test-packages--in-root
  '("README.md" "cost$HOME" "sub/README.md" "sub/b.txt" "sub/cost$HOME"
    "sub/~/x" "~/x")
  "The files of the tree.")

(defconst quarry-test-packages--in-sub '("README.md" "b.txt" "cost$HOME" "~/x")
  "The files below sub/ of the tree.")

(defun quarry-test-packages--file-prompts (dir)
  "Return the four file commands as (COMMAND DIRECTORY BASE FILES) in DIR.
BASE is the directory the candidates of the command are relative to.
All run in DIR's sub/, so that the project root is not that directory."
  (let ((sub (concat dir "sub/")))
    (append
     `((quarry-find-file ,sub ,dir ,quarry-test-packages--in-root)
       (quarry-find-file-in-directory ,sub ,sub ,quarry-test-packages--in-sub))
     (and (quarry-test-consult--consult-p)
          `((quarry-consult-find-file ,sub ,dir ,quarry-test-packages--in-root)
            (quarry-consult-find-file-in-directory
             ,sub ,sub ,quarry-test-packages--in-sub))))))

(defun quarry-test-packages--shown-lines ()
  "Return the lines that the prompt's overlays show below the input.
That is where vertico draws its candidates and group headings, in the
string before or after an overlay, depending on its version."
  (cl-loop for overlay in (overlays-in (point-min) (1+ (point-max)))
           for string = (seq-find (lambda (s) (and s (string-search "\n" s)))
                                  (list (overlay-get overlay 'before-string)
                                        (overlay-get overlay 'after-string)))
           when string
           append (cl-loop for line in (cdr (split-string
                                             (substring-no-properties string)
                                             "\n"))
                           unless (string-blank-p line)
                           collect (string-trim line))))

;;;; vertico

(ert-deftest quarry-test-packages-vertico-shows-quarry-order ()
  "vertico shows quarry's candidates in quarry's order, and RET visits one."
  (skip-unless (featurep 'vertico))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-vertico
      (pcase-dolist (`(,command ,directory ,base ,_)
                     (quarry-test-packages--file-prompts dir))
        (ert-info ((symbol-name command))
          ;; No candidate starts with "e", so that the usual completion
          ;; styles would show none.
          (let* ((target (if (equal base dir)
                             (quarry--root dir)
                           (concat dir "sub/")))
                 (expected (plist-get
                            (quarry-query (quarry--root dir) "e" 100 nil
                                          (and (not (equal target dir)) "sub/"))
                            :paths))
                 (shown nil)
                 (visited
                  (quarry-test-packages--run
                   command directory
                   "e C-c t <down> RET"
                   `(("C-c t" . ,(lambda ()
                                   ;; consult's candidates arrive later.
                                   (quarry-test--wait
                                    (lambda ()
                                      (equal (quarry-test-packages--shown-lines)
                                             expected))
                                    5)
                                   (setq shown
                                         (quarry-test-packages--shown-lines))))))))
            (should (> (length expected) 1))
            (should (equal shown expected))
            (should (equal (car visited) (concat base (nth 1 expected))))))))))

(ert-deftest quarry-test-packages-vertico-empty-input ()
  "Before any input, vertico shows every file in quarry's order."
  (skip-unless (featurep 'vertico))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-vertico
      (pcase-dolist (`(,command ,directory ,base ,files)
                     (quarry-test-packages--file-prompts dir))
        (ert-info ((symbol-name command))
          (let ((expected (plist-get
                           (quarry-query (quarry--root dir) "" 100 nil
                                         (and (not (equal base dir)) "sub/"))
                           :paths))
                (shown nil))
            (quarry-test-packages--run
             command directory "C-c w C-c v C-c t C-g"
             `(("C-c w" . ,(quarry-test-packages--await (length files)))
               ("C-c v" . ,(quarry-test-packages--await-shown (length files)))
               ("C-c t" . ,(lambda ()
                             (setq shown
                                   (quarry-test-packages--shown-lines))))))
            (should (equal (sort (copy-sequence expected) #'string<) files))
            (should (equal shown expected))))))))

;;;; embark

(defvar quarry-test-packages--target nil
  "The target that `quarry-test-packages--record' got last.")

(defun quarry-test-packages--record (target)
  "An embark action that records TARGET."
  (setq quarry-test-packages--target target))

(defmacro quarry-test-packages--with-embark (&rest body)
  "Run BODY with the recording action in `embark-file-map'.
The key is C-c r.  embark offers it for file targets only, keeps the
prompt open after it and shows no indicators."
  (declare (indent 0))
  `(let ((embark-file-map (define-keymap :parent embark-file-map
                            "C-c r" #'quarry-test-packages--record))
         (embark-indicators nil)
         (embark-quit-after-action nil))
     ,@body))

(ert-deftest quarry-test-packages-embark-target-is-the-file ()
  "embark takes each candidate of the four file prompts for its file."
  (skip-unless (and (featurep 'embark) (featurep 'vertico)))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-vertico
      (quarry-test-packages--with-embark
        (pcase-dolist (`(,command ,directory ,base ,files)
                       (quarry-test-packages--file-prompts dir))
          (ert-info ((symbol-name command))
            (let ((targets nil))
              (quarry-test-packages--run
               command directory
               (concat "C-c w C-c v "
                       (mapconcat (lambda (_) "C-c a C-c r C-c t <down>")
                                  files " ")
                       " C-g")
               `(("C-c w" . ,(quarry-test-packages--await (length files)))
                 ("C-c v" . ,(quarry-test-packages--await-shown (length files)))
                 ("C-c a" . embark-act)
                 ("C-c t" . ,(lambda ()
                               (push quarry-test-packages--target targets)
                               (setq quarry-test-packages--target nil)))))
              ;; An action reads the target as a file name, where a `~'
              ;; or `$HOME' that is not quoted is expanded.
              (should (equal (sort (mapcar (lambda (target)
                                             (file-name-unquote
                                              (substitute-in-file-name target)))
                                           targets)
                                   #'string<)
                             (mapcar (lambda (file) (concat base file))
                                     files))))))))))

(ert-deftest quarry-test-packages-embark-default-ui ()
  "Without vertico, embark takes the top candidate for its file."
  (skip-unless (featurep 'embark))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-embark
      (let ((sub (concat dir "sub/")))
        (setq quarry-test-packages--target nil)
        (quarry-test-packages--run 'quarry-find-file-in-directory sub
                                   "b . t C-c a C-c r C-g"
                                   '(("C-c a" . embark-act)))
        (should (equal quarry-test-packages--target (concat sub "b.txt")))))))

(ert-deftest quarry-test-packages-embark-dwim-visits-the-file ()
  "embark's default action runs the command again and visits the file."
  (skip-unless (and (featurep 'embark) (featurep 'vertico)))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-vertico
      (let ((embark-indicators nil))
        ;; The consult commands require a match, which the absolute or
        ;; relative name that embark types is as a query only.
        (pcase-dolist (`(,command ,directory ,base ,files)
                       (seq-take (quarry-test-packages--file-prompts dir) 2))
          (dotimes (n (length files))
            (ert-info ((format "%s, candidate %d" command n))
              (let* ((chosen nil)
                     (visited
                      (quarry-test-packages--run
                       command directory
                       (concat "C-c w C-c v "
                               (mapconcat (lambda (_) "<down>")
                                          (number-sequence 1 n) " ")
                               " C-c t C-c d")
                       `(("C-c w" . ,(quarry-test-packages--await
                                      (length files)))
                         ("C-c v" . ,(quarry-test-packages--await-shown
                                      (length files)))
                         ("C-c t" . ,(lambda ()
                                       (setq chosen
                                             (nth n (quarry-test-packages--shown-lines)))))
                         ("C-c d" . embark-dwim)))))
                (should (member chosen files))
                (should (equal (car visited) (concat base chosen)))))))))))

(ert-deftest quarry-test-packages-embark-dwim-keeps-the-directory ()
  "The default action stays in a directory chosen with a prefix argument."
  (skip-unless (and (featurep 'embark) (featurep 'vertico)))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-vertico
      (let* ((embark-indicators nil)
             (sub (concat dir "sub/"))
             ;; The directory is asked for first, from the root, where
             ;; a README.md exists too.
             (location
              (quarry-test-packages--run
               'quarry-find-file-in-directory dir
               "s u b / M-RET R E A D M E C-c t C-c d"
               `(("C-c t" . ,(lambda ()
                               (quarry-test--wait
                                (lambda ()
                                  (equal (quarry-test-packages--shown-lines)
                                         '("README.md")))
                                5)))
                 ("C-c d" . embark-dwim))
               "C-u ")))
        (should (equal location (list (concat sub "README.md") 1)))))))

;;;; embark and the live grep

(defconst quarry-test-packages--hits
  '("c.txt:3:the needle again" "src/a.txt:2:needle here"
    "src/b.el:1:needle el")
  "The hits of \"needle\" in `quarry-test-consult-grep--files'.")

(defun quarry-test-packages--grep (dir keys bindings)
  "Run `quarry-consult-grep-project' for DIR from src/ and type KEYS.
The input is \"needle\"; C-c w waits for its hits.  BINDINGS is as for
`quarry-test-packages--run'."
  (let ((project-find-functions (list (quarry-test--project-finder dir))))
    (quarry-test-packages--run
     'quarry-consult-grep-project (concat dir "src/")
     (concat "needle C-c w " keys)
     (cons (cons "C-c w" (quarry-test-packages--await
                          (length quarry-test-packages--hits)))
           bindings))))

(defun quarry-test-packages--result-buffer (mode)
  "Return the one buffer in major mode MODE."
  (let ((buffers (seq-filter (lambda (buffer)
                               (eq (buffer-local-value 'major-mode buffer) mode))
                             (buffer-list))))
    (should (= (length buffers) 1))
    (car buffers)))

(defun quarry-test-packages--check-hit (dir location hit)
  "Check that LOCATION is file and line of HIT, a candidate below DIR."
  (pcase-let ((`(,file ,line) (split-string hit ":")))
    (should (equal location (list (concat dir file) (string-to-number line))))))

(ert-deftest quarry-test-packages-embark-dwim-visits-the-hit ()
  "embark acts on a hit of the live grep as on its file and line."
  (skip-unless (and (quarry-consult-grep--available-p)
                    (featurep 'embark-consult) (featurep 'vertico)))
  (quarry-test-consult-grep--with-tree dir
    (quarry-test-packages--with-vertico
      (let ((embark-indicators nil)
            (shown nil))
        (let* ((location (quarry-test-packages--grep
                          dir "C-c v <down> C-c t C-c d"
                          `(("C-c v" . ,(quarry-test-packages--await-shown
                                         (length quarry-test-packages--hits)))
                            ("C-c t" . ,(lambda ()
                                          (setq shown
                                                (quarry-test-packages--shown-lines))))
                            ("C-c d" . embark-dwim))))
               ;; vertico shows the file as a heading above its hits.
               (hits (let ((file nil))
                       (cl-loop for line in shown
                                if (string-match-p "\\`[0-9]+:" line)
                                collect (concat file ":" line)
                                else do (setq file (car (split-string line)))))))
          (should (equal (sort (copy-sequence hits) #'string<)
                         quarry-test-packages--hits))
          (quarry-test-packages--check-hit dir location (nth 1 hits)))))))

(ert-deftest quarry-test-packages-embark-export-grep ()
  "`embark-export' of the live grep gives a `grep-mode' buffer of the hits."
  (skip-unless (and (quarry-consult-grep--available-p)
                    (featurep 'embark-consult)))
  (quarry-test-consult-grep--with-tree dir
    (let ((embark-indicators nil))
      (unwind-protect
          (progn
            (quarry-test-packages--grep dir "C-c e"
                                        '(("C-c e" . embark-export)))
            (with-current-buffer (quarry-test-packages--result-buffer 'grep-mode)
              (should (equal default-directory dir))
              (dolist (hit quarry-test-packages--hits)
                (goto-char (point-min))
                (should (search-forward (concat "\n" hit "\n") nil t))
                (forward-line -1)
                (let ((buffer (save-window-excursion
                                (compile-goto-error)
                                (window-buffer))))
                  (pcase-let ((`(,file ,line) (split-string hit ":")))
                    (should (equal (buffer-file-name buffer) (concat dir file)))
                    (with-current-buffer buffer
                      (should (= (line-number-at-pos) (string-to-number line))))
                    (kill-buffer buffer)))))
            (should-not (get-buffer quarry-grep-buffer-name)))
        (dolist (buffer (buffer-list))
          (when (eq (buffer-local-value 'major-mode buffer) 'grep-mode)
            (kill-buffer buffer)))))))

(ert-deftest quarry-test-packages-embark-collect-grep ()
  "`embark-collect' of the live grep lists the hits and visits them."
  (skip-unless (and (quarry-consult-grep--available-p)
                    (featurep 'embark-consult)))
  (quarry-test-consult-grep--with-tree dir
    (let ((embark-indicators nil))
      (unwind-protect
          (progn
            (quarry-test-packages--grep dir "C-c o"
                                        '(("C-c o" . embark-collect)))
            (with-current-buffer
                (quarry-test-packages--result-buffer 'embark-collect-mode)
              (should (equal default-directory dir))
              (dolist (hit quarry-test-packages--hits)
                (goto-char (point-min))
                ;; The file is in the group heading, not in the line.
                (pcase-let ((`(,_ ,line ,text) (split-string hit ":")))
                  (should (search-forward (concat line ":" text) nil t)))
                (let ((entry (line-beginning-position)))
                  (quarry-test-packages--check-hit
                   dir (save-window-excursion
                         (switch-to-buffer (current-buffer))
                         ;; The window has a point of its own.
                         (goto-char entry)
                         (push-button entry)
                         (quarry-test-packages--location))
                   hit)))))
        (dolist (buffer (buffer-list))
          (when (eq (buffer-local-value 'major-mode buffer) 'embark-collect-mode)
            (kill-buffer buffer)))))))

;;;; marginalia

(defun quarry-test-packages--annotations ()
  "Return (CANDIDATE . ANNOTATION) for the candidates of the prompt.
They come from the completion metadata, as a completion UI asks for
them; ANNOTATION is nil when there is no function for it."
  (let* ((table minibuffer-completion-table)
         (metadata (completion-metadata "" table nil))
         (affix (completion-metadata-get metadata 'affixation-function))
         (candidates (all-completions "" table)))
    (mapcar (lambda (row)
              (cons (substring-no-properties (car row))
                    (and affix (substring-no-properties (nth 2 row)))))
            (if affix
                (funcall affix candidates)
              (mapcar #'list candidates)))))

(ert-deftest quarry-test-packages-marginalia-annotates-the-file ()
  "marginalia annotates each file candidate with the attributes of its file."
  (skip-unless (featurep 'marginalia))
  (quarry-test-packages--with-tree dir
    (quarry-test-packages--with-mode marginalia-mode
      (pcase-dolist (`(,command ,directory ,base ,files)
                     (quarry-test-packages--file-prompts dir))
        (ert-info ((symbol-name command))
          (let ((annotations nil))
            (quarry-test-packages--run
             command directory "C-c w C-c t C-g"
             `(("C-c w" . ,(quarry-test-packages--await (length files)))
               ("C-c t" . ,(lambda ()
                             (setq annotations
                                   (quarry-test-packages--annotations))))))
            (should (equal (sort (mapcar #'car annotations) #'string<) files))
            (pcase-dolist (`(,name . ,annotation) annotations)
              ;; The size of the file below BASE, after its modes.  The
              ;; names repeat below sub/, with other sizes.
              (let ((size (file-attribute-size
                           (file-attributes
                            (file-name-quote (concat base name))))))
                (should
                 (string-match-p
                  (concat "-rw[-rwx]+ .*\\_<"
                          (regexp-quote (file-size-human-readable size))
                          "\\_>")
                  annotation))))))))))

(ert-deftest quarry-test-packages-marginalia-leaves-grep-alone ()
  "marginalia adds nothing to the hits of the live grep."
  (skip-unless (and (quarry-consult-grep--available-p) (featurep 'marginalia)))
  (quarry-test-consult-grep--with-tree dir
    (quarry-test-packages--with-mode marginalia-mode
      (let ((annotations nil))
        (quarry-test-packages--grep
         dir "C-c t C-g"
         `(("C-c t" . ,(lambda ()
                         (setq annotations
                               (quarry-test-packages--annotations))))))
        (should (equal (sort (mapcar #'car annotations) #'string<)
                       quarry-test-packages--hits))
        (should (equal (seq-uniq (mapcar (lambda (a) (or (cdr a) "")) annotations))
                       '("")))))))

(provide 'quarry-packages-tests)
;;; quarry-packages-tests.el ends here
