# Privater architecture

This document describes Privater 3.0.0 as implemented.

## System overview

Privater is one Rust process with an embedded React application. The CLI receives a security-root folder, derives a session master key after unlock, indexes the active folder, and exposes an authenticated HTTP API. The browser handles presentation only; it never receives the passphrase, salt, or encryption key.

```mermaid
flowchart LR
    CLI["Rust CLI"] --> API["Axum API"]
    API --> IDX["Session index and thumbnail cache"]
    API --> FS["Active folder"]
    WEB["Embedded React UI"] -->|"Bearer-authenticated HTTP"| API
    FS --> ENC["Self-contained .enc containers"]
    FS --> PLAIN["Ordinary files"]
```

## Components

- `src/main.rs`: CLI, startup, routes, and the embedded frontend.
- `src/state.rs`: shared server state and cached file entries.
- `src/auth.rs`: session cookie, launch code, bearer tokens, and phone pairing.
- `src/session.rs`: status, unlock, lock, and refresh.
- `src/vault.rs`: indexing, file IDs, physical names, decryption helpers, and atomic writes.
- `src/folders.rs`, `src/files.rs`, `src/text.rs`, `src/playback.rs`: folder, file, text-editing, and video playback/probe handlers.
- `src/tests.rs`: server tests; `tests/format_compat.rs` keeps older `.enc` fixtures decrypting.
- `src/video.rs` and `src/mediafoundation.rs`: video previews via Windows Media Foundation with an FFmpeg fallback.
- `src/container.rs`: container parsing, key derivation, authenticated metadata, and chunk encryption/decryption.
- `src/bin/encrypt_files.rs` and `decrypt_files.rs`: batch command-line tools.
- `frontend/src/main.tsx`: gallery, navigation, uploads, downloads, moves, lightbox, and file actions.
- `frontend/src/TextEditor.tsx`: Markdown editor/preview and native UTF-8 text editor with JSON validation.

Vite builds `frontend/dist`; `rust-embed` includes those assets in `privater.exe`.

## Runtime state

`AppState` holds:

- immutable canonical security-root folder;
- mutable active folder constrained below that root;
- read-only and filename-hiding options;
- a random process session token and a one-time launch code;
- the startup salt in zeroizing memory;
- an optional zeroizing 32-byte master key while unlocked;
- a session-only map of file IDs to metadata, physical paths, encryption state, and optional thumbnails.

Locking removes the master key and clears the cache. Restarting invalidates every session. No key, verifier, manifest, database, or cache file is written.

## Authentication and network model

At startup, the server generates a random 64-character session token and a separate 32-character one-time launch code, and opens `/login?code=…`. The login handler accepts the code once, sets an HttpOnly, SameSite=Strict session cookie, and redirects to `/`, so the address bar and browser history only ever hold a spent code and page scripts cannot read the token. Because cookies ignore ports (another local service on `127.0.0.1` is the same site), cookie-authenticated requests must also carry the `X-Privater` header, which a foreign origin cannot add without a CORS preflight. A Bearer header is still accepted for non-browser clients. Each API handler checks the credential.

The default bind address is loopback. A non-loopback `--address` deliberately exposes the HTTP service to the LAN and produces a warning. TLS, centralized origin/host validation, rate limiting, and a multi-user authorization model are not implemented; LAN mode is therefore restricted to trusted networks.

## Unlock and key derivation

The user supplies a startup salt and enters a passphrase. Argon2id derives one 32-byte session master key from both values. The passphrase is discarded after derivation. A wrong passphrase, wrong salt, unsupported container, or damaged ciphertext produces an authentication failure for that individual container; it does not block access to other files.

The startup salt is not stored. Recovery requires the container, compatible software, the identical passphrase, and identical salt.

## Container format

Each `.enc` file is independently portable and contains:

1. magic bytes and a length-prefixed JSON header;
2. random file ID and nonce seed;
3. authenticated encrypted metadata;
4. independently authenticated content chunks.

HKDF-SHA-256 derives per-file metadata and content keys from the session master key and random file ID. XChaCha20-Poly1305 encrypts metadata and content. Header bytes and chunk indexes are authenticated as associated data. Metadata contains the original filename, MIME type, plaintext length, import timestamp, optional JPEG thumbnail, and optional video contact sheet. Adding the contact-sheet JSON field does not change the cryptographic/chunk layout.

The application supports one current pre-production container version; legacy formats are not retained.

## Mixed-file index

The indexer processes regular files in the active folder except `.privater-*` temporary/backup artifacts:

- `.enc` files are authenticated and indexed from encrypted metadata;
- ordinary files use filesystem metadata, MIME guessing, direct image thumbnails, and video previews (Windows Media Foundation, FFmpeg fallback) cached under `.privater-cache`;
- failed `.enc` files remain visible with physical size/name and an error state.

An opaque API ID is SHA-256 of the physical filename. Renaming or toggling encryption changes the ID. Indexing and thumbnail work runs in a bounded Rayon pool of up to four threads. The cache exists only for the session and is rebuilt on unlock, refresh, folder changes, and encryption-state changes.

## File operations

- Uploads arrive as multipart plaintext, are encrypted in memory, written to a hidden partial file, and renamed into place.
- Rename and overwrite conflict modes are decided once per upload batch.
- Downloads decrypt containers in memory; ordinary files are read directly.
- Multiple downloads are assembled into an in-memory ZIP.
- Delete permanently removes physical files and updates the cache.
- Move resolves a canonical destination below the CLI root and never overwrites an existing file.
- Encrypt converts an ordinary file into a self-contained container, respecting hashed-name mode.
- Decrypt authenticates a container and restores its internal original filename.
- Encryption/decryption refuses destination collisions and removes the source only after writing the destination successfully.

## Text editing

UTF-8 `.md`, `.json`, `.toml`, and `.txt` files up to 5 MiB can be opened. Markdown uses `@uiw/react-md-editor/nohighlight`; rendered output passes through `rehype-sanitize`. JSON/TOML/TXT use a full-height native textarea. JSON is validated live and again at the Rust trust boundary.

Plain saves use same-directory partial/backup replacement. Encrypted saves decrypt in memory, update metadata, re-encrypt in memory, and atomically replace the container. Plaintext temporary files are not intentionally created for encrypted edits.

## Frontend behavior

The React UI provides responsive page and thumbnail sizing, automatic viewport-based page size, debounced filtering, sorting, keyboard selection, upload progress, clickable pagination, refresh status, subfolder selection, batch actions, encrypted badges, and an image lightbox that transitions from thumbnail/loading state to full content.

For video uploads, the browser seeks to 16 evenly distributed frames, draws a 4×4 JPEG contact sheet and representative thumbnail using canvas, and sends both before the original multipart file. Decode or timeout failures are ignored and leave the normal video icon. Encrypted previews live inside authenticated metadata. Ordinary videos are decoded in memory by Windows Media Foundation (`src/mediafoundation.rs`), falling back to FFmpeg/FFprobe when both commands are available; their hashed cache files are disposable and invalidated by path, size, or modification time.

Video playback uses a short-lived, file-scoped HttpOnly cookie obtained with the session credential. The backend serves bounded byte ranges and authenticates every decrypted container chunk used in a response. Closing the player revokes the playback session; locking clears all playback sessions. Responses are marked no-store. Playback does not intentionally write plaintext video files, although the browser and operating system may retain plaintext in memory, caches, swap, or crash dumps. Uploads use browser-generated previews only and no longer create a temporary plaintext video for FFmpeg.

MP4Box.js inspects MP4/MOV metadata through authenticated range requests and reads subtitle samples for `tx3g` and `wvtt` tracks. The browser converts those samples into in-memory WebVTT tracks, revokes their object URLs when the player closes, and retains the separate same-name `.vtt` subtitle option. Unsupported embedded formats are reported; fragmented subtitle tracks are not yet supported.

Visible video cards obtain duration through a separate, short-lived range session and browser media metadata. Probes are limited to three concurrent requests and do not interfere with player sessions. Unsupported or unreadable media omit the duration badge. File-type badges use the original filename available after unlock.

Browser object URLs are revoked during cleanup. Decrypted responses use `Cache-Control: no-store`, but the operating system/browser may still persist downloads outside Privater's control.

## Security boundaries and known limitations

- The format and implementation have not received independent review.
- Same-user malware, debugging, swap, crash dumps, and a compromised operating system are outside the protection boundary.
- LAN traffic is plaintext HTTP.
- Upload, content, and ZIP paths can buffer complete files and are unsuitable for arbitrarily large data.
- Deletes are permanent and have no application trash/undo.
- Deterministic hidden filenames conceal casual viewing but permit guessing common filenames and reveal equality.
- The application does not lock a vault against a second Privater process.
- No automatic inactivity lock is implemented.

## Build and verification

`build.bat` installs frontend dependencies, runs the TypeScript/Vite production build, builds optimized Rust binaries, and publishes all three executables. Cryptographic tests cover round trips, randomized ciphertext, credential requirements, tamper detection, and deterministic hidden filename behavior.
