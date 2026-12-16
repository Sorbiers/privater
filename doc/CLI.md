# Command-line reference

All commands require the same `--salt <value>` used when the relevant containers were encrypted. Commands prompt for a hidden passphrase unless a passphrase file is explicitly supplied.

## Web application

```powershell
privater.exe "<vault-folder>" --salt "<salt>"
```

Options:

- `--address <ip>`: bind interface; default `127.0.0.1`.
- `--port <port>`: port; default `0` asks the OS to select one.
- `--no-open`: suppress automatic browser launch.
- `--read-only`: disable uploads, edits, encryption-state changes, moves, and deletes.
- `--hide-filenames`: use a deterministic 24-hex-character physical name for new encrypted containers.
- `--phone`: enable LAN phone pairing; unlock locally on the laptop first.
- `--session-code <four digits>`: choose the one-time phone pairing code; otherwise a random code is printed. Requires `--phone`.

Phone mode listens on all IPv4 interfaces and prints the phone URL and pairing code. The code expires after ten minutes or five incorrect attempts and can be used once. Phone traffic and Chromecast media are unencrypted HTTP; use only a trusted local network. Chromecast does not need `--phone`: without it, starting Cast opens a temporary listener on the LAN address that serves only ticketed cast media and subtitles, and stopping Cast or locking the vault closes it. Locking the vault revokes active casting. A phone cannot unlock the vault; unlock it on the laptop.

The vault folder must already exist. Subfolder navigation remains constrained below this initial root.

## Batch encryption

```powershell
encrypt_files.exe "<source-mask>" "<destination-folder>" --salt "<salt>"
```

The source is a filesystem glob. Each matching regular file becomes an independently portable `.enc` container. The destination is created if necessary. Relevant options include hashed physical names, conflict policy, and passphrase-file input; use `encrypt_files.exe --help` for the authoritative list.

## Batch decryption

```powershell
decrypt_files.exe "<container-mask>" "<destination-folder>" --salt "<salt>"
```

The mask may select physical `.enc` names or decrypted internal filenames. Output uses the authenticated internal filename, applies the selected collision policy, writes a partial file, and renames it after successful authentication.

## Passphrase files

Automation can use `--passphrase-file <path>`. This exposes the passphrase to filesystem permissions, backups, indexing, and other processes. Prefer the interactive prompt and never commit a passphrase file.

## Exit behavior

Commands report skipped files and failures to the console and return a nonzero status for fatal setup or processing errors. Wrong salt/passphrase, corrupt data, and unsupported containers are reported as authentication/decryption failures without producing partial plaintext output.
