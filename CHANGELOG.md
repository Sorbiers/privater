# Changelog

## 3.2.1 — 2026-12-16

### Fixed

- Chromecast casting no longer requires `--phone`. When Privater listens on loopback only, starting Cast opens a temporary listener on the LAN address that serves only the ticketed cast media and subtitles; stopping Cast or locking the vault closes it.

## 3.2.0 — 2026-12-16

### Added

- Phone access on the trusted local network with a one-time pairing code (`--phone`).
- Chromecast casting of photos and videos, with embedded subtitles.
- PDF and 3MF thumbnails, and an in-app PDF viewer.
- Video previews through built-in Windows Media Foundation, with no FFmpeg needed; FFmpeg next to the executable or in `PATH` stays as a fallback.
- Format compatibility tests with fixed version-1 `.enc` fixtures.

### Changed

- Sign-in now uses a one-time launch link exchanged for an HttpOnly cookie; the session token no longer appears in URLs or browser storage.
- Executables are statically linked and no longer need the Visual C++ runtime.
- `encrypt_files` builds video previews in memory and no longer writes them to `%TEMP%`.
- Missing preview tools are reported once instead of failing silently.

### Fixed

- Thumbnails overflowing their card frames while scrolling on phones.
- Media Foundation previews failing for paths in `\\?\` form.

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
