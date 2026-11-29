;;; demo.el --- before/after for neomacs PR 900  -*- lexical-binding: t; -*-
;; neomacs -Q -l demo.el   (NEOMACS_DEMO_POLICY=snap|preserve)

(setq inhibit-startup-screen t)
(menu-bar-mode -1) (tool-bar-mode -1) (scroll-bar-mode -1)
;; Hack at 12px: advance 1233/2048 em = 7.22px on a 7px column grid
(set-frame-font (font-spec :family (or (getenv "NEOMACS_DEMO_FONT") "Hack Nerd Font")
                           :weight 'bold :size (string-to-number (or (getenv "NEOMACS_DEMO_SIZE") "12")))
                nil t)
(setq neomacs-glyph-advance-quantization
      (intern (or (getenv "NEOMACS_DEMO_POLICY") "snap")))
(set-frame-size (selected-frame) 72 20)

(defun demo-cell (text width face)
  (propertize (string-pad text width) 'face face))

(with-current-buffer (get-buffer-create "*demo*")
  (let ((faces '(font-lock-keyword-face font-lock-string-face
                 font-lock-type-face font-lock-constant-face))
        (rows '(("name" "lang" "stars" "license" "status")
                ("ripgrep" "Rust" "48213" "MIT" "stable")
                ("fzf" "Go" "65120" "MIT" "stable")
                ("htop" "C" "6571" "GPL-2.0" "stable")
                ("neovim" "C/Lua" "83004" "Apache" "active")
                ("bat" "Rust" "49870" "MIT" "stable")
                ("jq" "C" "30416" "MIT" "stable"))))
    (insert (format "neomacs-glyph-advance-quantization = %s\n\n"
                    neomacs-glyph-advance-quantization))
    (dolist (row rows)
      (let ((i 0))
        (dolist (cell row)
          ;; one face per column: every face boundary is a new run
          (insert (demo-cell cell 12 (nth (% (+ i (length cell)) 4) faces)))
          (setq i (1+ i))))
      (insert "|\n"))
    (insert "\n")
    (dolist (n '(31 17 44 8 26))
      (insert (propertize (make-string n ?█) 'face 'font-lock-string-face)
              (make-string (- 50 n) ?·) (format "| %2d\n" n)))
    (insert "\n" (mapconcat (lambda (_) "0123456789") (number-sequence 1 6) "") "\n")
    (dotimes (i 6)
      (insert (propertize "abcde" 'face (nth (% i 4) faces)) "fghij"))
    (insert "\n"))
  (goto-char (point-min))
  (setq cursor-type nil)
  (switch-to-buffer (current-buffer)))
