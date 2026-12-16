# Privater

Privater 3.2.1 is a local-first file gallery launched from a command line. It displays ordinary files and self-contained encrypted `.enc` containers in one browser interface, with image and video previews, pagination, filtering, uploads, downloads, deletion, moves, encryption/decryption, and text editing.

**Website:** [docsbreeze.com](https://docsbreeze.com) · **Download:** [latest release](https://github.com/Sorbiers/privater/releases/latest) · **Questions:** [Discussions](https://github.com/Sorbiers/privater/discussions)

![Privater overview: an encrypted folder and files to protect feed Privater on a Windows PC, which shows them on this PC, a phone, or a TV through Chromecast. A lost passphrase cannot be recovered.](doc/img/privater-overview.svg)

![The Privater gallery in a browser: encrypted PDF documents, photos and videos with previews, and an open file menu with Play video, Cast, Download and Decrypt. Demo files.](doc/img/privater-gallery.webp)

> Privater is a personal privacy tool, not an independently audited cryptographic product. Keep backups. A forgotten passphrase or salt cannot be recovered.

## Features

- Rust/Axum backend with an embedded React frontend
- Mixed plain and encrypted files, with encrypted items marked by a lock badge
- XChaCha20-Poly1305 authenticated encryption, Argon2id key derivation, and HKDF-SHA-256 key separation
- Independently portable `.enc` containers with encrypted filenames, metadata, thumbnails, and content
- Optional deterministic hashed container names
- Responsive thumbnail grid, pagination, live filename filtering, selection, and lightbox
- Drag-and-drop uploads with progress and rename/overwrite conflict handling
- Single and ZIP downloads, deletion, subfolder switching, and file moves
- Markdown source/live preview and UTF-8 editing for Markdown, JSON, TOML, and text files
- JSON validation in the browser and backend
- Video gallery thumbnails and 4×4 contact sheets, generated in-browser during upload
- Video previews for ordinary videos and batch CLI encryption through built-in Windows Media Foundation, with optional FFmpeg/FFprobe as a fallback
- In-browser video playback with authenticated, seekable decryption
- PDF first-page thumbnails and in-browser preview with page navigation and zoom
- Embedded 3MF thumbnails for plain and encrypted files
- Batch `encrypt_files` and `decrypt_files` commands

## Requirements

- Rust stable toolchain
- Node.js and npm
- Windows is the currently tested target

## Build

```powershell
build.bat
```

The script installs frontend dependencies, builds the embedded web application, builds optimized Rust binaries, and publishes:

- `privater.exe`
- `encrypt_files.exe`
- `decrypt_files.exe`

Build products, dependency folders, vault data, encrypted containers, and executables are excluded from Git.

## Run

```powershell
privater.exe "<vault-folder>" --salt "<salt>"
```

The app binds to `127.0.0.1` and selects an available port by default. Useful options:

```text
--address <ip>       Bind another interface; non-loopback values expose the app to the LAN
--port <port>        Use a fixed port; 0 selects an available port
--no-open            Do not open the browser automatically
--read-only          Disable modifications
--hide-filenames     Store encrypted containers under deterministic hashed names
--phone              Enable phone pairing on the trusted LAN
--session-code 0042  Set a four-digit one-time phone pairing code (requires --phone)
```

The salt is not secret, but the identical salt and passphrase are required to decrypt containers. Neither is stored by Privater.

To use a phone, run `privater.exe "<vault-folder>" --salt "<salt>" --phone --session-code 0042`, unlock the vault in the laptop browser, and open the printed LAN address on the phone. Enter the printed code on the phone within ten minutes. The code permits one pairing and is disabled after five incorrect attempts; the phone receives a separate random session credential and cannot unlock the vault. Restart Privater for a new pairing code.

Chromecast works with or without `--phone`. Without it the app stays on loopback, and starting Cast opens a separate listener on the laptop's LAN address that serves only the ticketed cast media and subtitles; stopping Cast or locking the vault closes it. Windows may ask once to allow `privater.exe` on private networks. The Cast action is available on media files; select images, videos, or audio and choose Cast queue. Images advance after the selected slide duration and videos or audio advance when playback ends. Cast controls include previous, next, seeking, and playback speed (when supported by the receiver). If discovery does not find the device, enter its local IPv4 address in the Cast dialog.

Phone pairing, browsing, and Cast media use HTTP on the LAN. The pairing code, phone session credential, filenames, decrypted media, and subtitles may be observed by network participants. Use only a trusted home network. Cast media access uses a random, expiring ticket scoped to the chosen device IP and selected files; stopping Cast or locking the vault revokes it. Device identity is not independently verified, so a hostile LAN device could impersonate a Chromecast. No plaintext media files are intentionally created for casting. Device and browser codec support varies, and Chromecast may need internet access to load its default receiver.

Video preview generation is optional. Web uploads use browser video decoding and silently fall back to a video icon for unsupported codecs. Ordinary videos and `encrypt_files` get previews, frame size, and duration from Windows Media Foundation, the same built-in codecs Explorer uses; frames are decoded in memory and the Windows thumbnail cache is not used. Formats Windows cannot decode (for example some MKV, or HEVC/VP9/AV1 without the Store codec extensions) fall back to `ffmpeg.exe` and `ffprobe.exe` found next to the executable (directly, in `ffmpeg\`, or in `ffmpeg\bin\`) or in `PATH`. On Windows N/KN editions without the Media Feature Pack only the FFmpeg fallback is available. Ordinary-file previews are disposable under `.privater-cache`; encrypted previews are embedded and authenticated in the `.enc` metadata.

Video playback decrypts requested chunks in memory without creating a plaintext video file. Browser codec support varies. Browser and operating-system caches, swap, and crash dumps remain outside Privater's control. Upload preview generation does not write a plaintext video file; previews may be unavailable if browser decoding fails.

Newly encrypted videos can store their frame dimensions and duration inside the encrypted metadata when the browser or FFprobe can read them. The player offers subtitle tracks exposed by the browser; embedded subtitle support varies by browser, container, and codec.

For a separate WebVTT subtitle, place `video-name.vtt` in the same vault folder as `video-name.mp4`. Either file may be encrypted; matching uses their original names. The player loads the subtitle in memory and enables it by default.

For MP4/MOV videos, the player also reads embedded `tx3g`/`mov_text` and `wvtt` subtitle tracks with MP4Box.js. Choose a track in the player; a same-name WebVTT file takes precedence when available. Embedded subtitle extraction uses authenticated range reads and does not intentionally write plaintext files. Image-based subtitles, TTML, fragmented MP4 subtitle tracks, and other containers are not currently supported by this extractor.

See [CLI documentation](doc/CLI.md), [API documentation](doc/API.md), and [architecture](doc/ARCHITECT.md).

## Security boundaries

- The default loopback mode is intended for one trusted computer.
- LAN mode uses HTTP and should only be used on a trusted network.
- The session token is generated for each process and kept in an HttpOnly cookie; the launch URL carries only a one-time code.
- Decrypted previews and downloads can be exposed to the browser, operating system, antivirus software, backups, or malware while the app is unlocked.
- Several large-file paths buffer complete files in memory.
- The container design has not received an independent cryptographic audit.

Please report security issues privately as described in [SECURITY.md](SECURITY.md).

## Issues and discussions

- Found a bug? Open an [issue](https://github.com/Sorbiers/privater/issues) with the Privater version, your Windows version, and the steps to reproduce it. Never attach real encrypted files, passphrases, or salts.
- Questions, ideas, and show-and-tell go to [Discussions](https://github.com/Sorbiers/privater/discussions).
- Security problems: do not open a public issue; follow [SECURITY.md](SECURITY.md).

## Sponsor

Privater is free and open source. If it is useful to you, you can support its development:

- [Buy me a coffee on Ko-fi](https://ko-fi.com/sorbiers)

Stars, bug reports, and spreading the word help too.

## License

MIT. See [LICENSE](LICENSE).
