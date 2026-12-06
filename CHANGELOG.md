# Changelog

## 0.1.4 — 2026-12-06

### Fixed
- Ollama models (`m_ollama`): Ollama 0.40+ (Go 1.23+) rejects NTFS directory junctions in `filepath.EvalSymlinks`, which hid every migrated model. Migrating Ollama models now moves the folder directly (default `{drive}:\Ollama\models`, without a junction) and writes the user environment variable `HKCU\Environment\OLLAMA_MODELS`, broadcasting `WM_SETTINGCHANGE` with a non-blocking timeout (`SendMessageTimeoutW`). Existing custom `OLLAMA_MODELS` paths are refused rather than overwritten, an interrupted switch rolls the variable back, and undoing restores the folder (clearing recreated empty directory skeletons) and restores or removes `OLLAMA_MODELS` (#9).
- Cross-version migration resume (`0.1.2` → `0.1.4`): resuming a migration whose journal was written by 0.1.2 (`parts: null`) moves the inline `<file>.part` files in the target that match unfinished source files, whole, into `.<name>.strandline-legacy-parts` beside the target before switching to `.strandline-parts`. The old journal cannot prove they were its own, so they are never deleted or recycled. The folder is saved in the journal and carries a list of what it holds, written before anything moves, so the migration's activity entry names it also after a pause, a cancel, a resume or a hard kill (#9).
- Migration environment variable (`OLLAMA_MODELS`): the store it is written to (sandbox file or `HKCU\Environment`) is chosen from the scan the migration runs on and recorded with it; recovery and undo use the recorded store, never the current settings. Committing, rolling back and undoing only change a value this migration still owns, so a path the user set meanwhile is kept (a commit then rolls the migration back). Start-up recovery and undo save their progress in stages, so a second hard kill or a failed registry write is retried instead of lost, and a journal that cannot be removed rolls the migration back instead of reporting it done. Each stage must reach the disk before the next step runs; a recovery that cannot finish keeps its entry. A switch cut short after the backup reached the Recycle Bin is put back also when the app recreated empty folders at the old path. A cut-short undo recognises the original only by the identity of the folder it renamed back, and a variable that already pointed at the target keeps its original bytes and type and is never rolled back, since this migration did not write it. A migration does not start until its pending record is on disk, and records the number of its set-aside folder there, so scenario F names exactly its own. A switch cut short whose original is in the Recycle Bin while new files appeared at the old path is reported as a conflict with the switch kept on record (#9).
- Unlinked migrations (`link: false`): a hard kill or power cut after the journal was removed (just before the undo record was saved) now recovers its 搬回 entry at the next start-up, also when the app recreated empty folders at the original path meanwhile, and undoing a move gives way to such folders (#9).

### Added
- Real-installer Windows cloud checks (`.github/workflows/realdevice.yml`, `workflow_dispatch`), a trial feedback issue template, and trial instructions in the READMEs (#9). The run fails unless every requested item ran every check and passed: a kill phase not hit, an item the runner cannot test, and a `0.1.2` run that left no `.part` files to resume over are reported and never counted as passed.

## 0.1.3 — 2026-12-04

### Fixed
- Recycle Bin limit: the space already used in the Recycle Bin is now checked on the volume of each recycled path, not on the drive passed in by the caller. Resumed migrations no longer fail for no reason, or overfill the target drive's Recycle Bin (#4).
- Migration journal: keys in `.strandline-migrate.json` are validated before use, so a malformed or tampered journal can no longer point recycling outside the target folder; the journal is written to a temporary file and atomically replaced (#5).
- Migration killed during the switch (Task Manager, power cut): the original folder no longer stays renamed to `<name>.strandline-old` with nothing at its path. The switch is recorded in the journal before the rename, and the original is put back at start-up and before any retry, also when the junction had already been made or the backup was already in the Recycle Bin. Empty folders an app recreated at the old path give way; a file there stops it with a message naming both places.
- Migration resume: a source that holds far fewer of the files the journal recorded (e.g. a folder an app recreated after such a crash) is no longer resumed, so the verified copies are never sent to the Recycle Bin as "no longer in the source".
- Migration temporary files: copies are written in the migration's own folder next to the target (`.<name>.strandline-parts`); what a hard kill leaves there is cleared by the next run, and no `.part` file ends up inside the target or shows through the junction. A user's own `.part` files are still never touched.
- Migration undo after a crash: a migration killed after the junction was made can be undone. A switch cut short is rolled back; one that had finished but whose record was not saved gets its 搬回 entry at the next start-up.
- Settings file (`strandline.json`): written to a temporary file, flushed to the disk and then put in place in one step, so a power cut leaves the old or the new file whole. A damaged file is no longer silently replaced by defaults: it is kept as `strandline.json.damaged-<time>` and reported in the activity log; a file that cannot be read is never written over.

### Security
- Tauri upgraded to 2.13.0, which moves the Linux GTK stack to `glib` 0.22 and updates `cookie` to 0.18.3, closing the `glib` and `cookie` security alerts (#6).

## 0.1.2 — 2026-12-01

### Fixed
- Cross-drive moves: temporary files are now owned by the move that created them; a user's existing `.part` file is no longer deleted or overwritten (#1).
- Migration and resume integrity: copies and resumed copies are verified by content, the switch-over step re-checks the source exclusively before replacing it, and when the Recycle Bin refuses a file the original is put back safely (#2).

## 0.1.1 — 2026-11-28

### Fixed
- The production build lost every background and chart colour: the CSS minifier rewrote `light-dark()` into variables that ignore the theme set by the app. `light-dark()` is now kept as is (supported by WebView2 and all current browsers).
- Space map: the 30-day tide curve produced invalid SVG (`NaN`) when there was no history yet, e.g. on first run.
- Overview: at the desktop minimum width the growth list names were cut to one character; the panels now reflow into two rows.
- Space map: the 全部 / 可清理 / 可迁移 switch no longer gets squeezed in narrow windows.

### Changed
- Fonts are bundled (~110 KB) instead of loaded from Google Fonts. The app makes no network requests; the desktop CSP no longer allows any font host. Chinese body text uses the system UI font.
- The version shown in Settings comes from `package.json`.

### Added
- `npm run smoke`: a headless-browser check of the production build (theme colours, local fonts, no external requests, no console errors, narrow layouts), run in CI and before release builds.
- `npm run shots`: re-shoots the README screenshots of the web demo from the production build.

## 0.1.0 — 2026-11-23

First version: space map, cleaning suggestions, large files, duplicates, rules, verified folder migration with junctions, activity and tide calendar; read-only by default, Recycle Bin only, hard-coded protected paths. Not published as a release (its build had the colour bug fixed in 0.1.1).
