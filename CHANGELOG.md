# Changelog

## 3.1.0 — 2026-09-05

### Added

- Video thumbnails, contact sheets, and in-app audio playback.
- Folder creation, encrypted folder titles, and recursive folder drag-and-drop uploads.
- Per-upload choice to conceal outer container filenames.

### Changed

- Upload conflict handling now supports skipping individual conflicting files and reports progress per file.
- Video previews fall back to locally installed FFmpeg when browser preview generation is unavailable.

## 3.0.0 — 2026-08-03

### Added

- Mixed ordinary and encrypted file display with encrypted-item badges.
- Markdown source editing with sanitized live preview.
- Full-height UTF-8 editors for JSON, TOML, and TXT files.
- Live and backend JSON validation.
- Atomic editing of plain and encrypted text files.
- Per-file Encrypt and Decrypt actions with collision protection.
- Text-file and encryption-state API endpoints.

### Changed

- Folder indexing now includes ordinary files as well as `.enc` containers.
- Failed container authentication is represented per file and does not block folder access.

## 2.3.0 — 2026-08-02

- Added per-file actions, selected-file moves, secured subfolder selection, physical container names in tooltips/lightbox, and collision-safe backend moves.

## 2.2.2 — 2026-08-02

- Fixed the batch-deletion deadlock and added deletion progress and backend diagnostics.

## 2.2.1 — 2026-08-02

- Made undecryptable containers visible as error cards without blocking folder access.

## 2.2.0 — 2026-08-02

- Consolidated pre-production containers into one format using a required startup salt and one in-memory session master key.

## 2.1.0 — 2026-08-02

- Added native batch encryption/decryption commands and publishing of all three executables.

## 2.0.0 — 2026-08-02

- Added session-only metadata/thumbnail caching, refresh, responsive page sizing, thumbnail sizing, and subfolder switching.

## 1.0.0 — 2026-08-02

- Initial local gallery, self-contained encrypted containers, uploads, downloads, deletion, filtering, pagination, and lightbox.
