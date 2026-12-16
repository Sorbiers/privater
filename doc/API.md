# Privater HTTP API

This documents Privater 3.0.0. The API is process-local and not versioned for third-party compatibility.

## Authentication

The CLI generates a random session token and a separate one-time launch code, and opens `/login?code=<launch-code>`. `GET /login` accepts the code once, sets the session cookie, and redirects to `/`:

```http
Set-Cookie: privater_session_<port>=<session-token>; HttpOnly; SameSite=Strict; Path=/; Max-Age=604800
```

The cookie name includes the port so several instances on `127.0.0.1` do not overwrite each other. Cookie-authenticated requests must also send the anti-forgery header below; another origin cannot add it without a CORS preflight, which Privater never grants:

```http
X-Privater: 1
```

Clients other than the web app may instead send `Authorization: Bearer <session-token>`. Phone pairing (`POST /api/pair`) answers `204` and sets the same cookie with the phone's own session token, which cannot unlock the vault. Restarting the process invalidates all sessions. Missing or incorrect credentials return `401`. Decrypted responses use `Cache-Control: no-store`.

## Common status codes

- `204`: operation completed with no response body.
- `400`: invalid input, unsupported UTF-8/text request, or invalid JSON.
- `401`: missing/invalid session cookie, `X-Privater` header, or bearer token.
- `403`: modification attempted in read-only mode.
- `404`: unknown file or route.
- `409`: destination collision or invalid current state.
- `413`: configured size limit exceeded.
- `415`: unsupported file type for the operation.
- `422`: selected encrypted container cannot be decrypted.
- `423`: vault is locked.
- `500`: filesystem, encryption, or internal failure.

Errors are currently short plain-text responses unless an endpoint explicitly returns JSON.

## Status and session

### `GET /api/status`

Returns:

```json
{"locked":true,"readOnly":false,"vaultName":"vault"}
```

### `POST /api/unlock`

Body: `{"passphrase":"..."}`. Derives the session master key and indexes the active folder. Individual failed containers remain error items rather than failing the complete unlock. Returns `204`.

### `POST /api/lock`

Clears the master key and index. Returns `204`.

### `POST /api/refresh`

Rebuilds the active-folder index. Requires an unlocked session. Returns `204`.

## File listing

### `GET /api/files`

Query parameters:

- `page`: one-based page, default `1`.
- `pageSize`: `1..200`.
- `sort`: `name`, `newest`, `size`, or `type`.
- `q`: case-insensitive filename substring.

Response:

```json
{
  "items": [{
    "id": "opaque-sha256-id",
    "filename": "picture.png",
    "storageFilename": "picture.png.enc",
    "mime": "image/png",
    "size": 12345,
    "importedMs": 1785750000000,
    "hasThumbnail": true,
    "hasContactSheet": false,
    "decryptionFailed": false,
    "encrypted": true
  }],
  "page": 1,
  "pageSize": 20,
  "total": 1
}
```

Ordinary files and `.enc` containers share this model. `storageFilename` is the actual disk name. Only encrypted containers can have `decryptionFailed: true`. IDs change when the physical name changes.

## Preview and download

### `GET /api/files/{id}/thumbnail`

Returns JPEG thumbnail bytes. Encrypted thumbnails are authenticated/decrypted from metadata; ordinary image thumbnails are generated during indexing.

### `GET /api/files/{id}/contact-sheet`

Returns an embedded or cached JPEG 4×4 video contact sheet. Returns `404` when preview generation was unavailable or unsupported. It never decrypts or returns the original video content.

### `GET /api/files/{id}/content`

Returns inline original bytes and MIME type for preview.

### `GET /api/files/{id}/download`

Returns original bytes with attachment disposition using the logical filename.

### `POST /api/files/download`

Body: `{"ids":["..."]}`. Returns a ZIP of selected logical files. An empty list means all indexed files. Failed containers are skipped.

## Upload and conflicts

### `POST /api/files/conflicts`

Body: `{"filenames":["one.png","two.txt"]}`. Returns filenames whose logical or calculated encrypted destination already exists.

### `POST /api/files?conflict=<policy>`

Multipart form with repeated `files` fields. Policy is `rename` or `overwrite`. Uploads are always stored as authenticated encrypted containers; hashed physical naming follows the CLI option. Returns `{"uploaded":2}`.

## Delete

### `DELETE /api/files/{id}`

Permanently deletes one physical file.

### `POST /api/files/delete`

Body: `{"ids":["..."]}`. Returns:

```json
{"requested":2,"deleted":2,"failed":0,"errors":[]}
```

An empty list deletes nothing.

## Folders and moves

### `GET /api/folders?path=<relative-path>`

Lists direct subfolders beneath the canonical CLI root and reports the current relative path and optional parent.

### `POST /api/folders/change`

Body: `{"path":"relative/subfolder"}`. Authenticates and indexes the destination before changing the active folder.

### `POST /api/files/move`

Body: `{"ids":["..."],"destination":"relative/subfolder"}`. Moves physical files without overwrite and returns requested/moved/failed counts plus errors.

All paths are resolved and canonicalized below the original CLI root; client-supplied absolute paths and traversal are rejected.

## Text files

Supported logical extensions are `.md`, `.json`, `.toml`, and `.txt`. Content must be UTF-8 and no larger than 5 MiB.

### `GET /api/files/{id}/text`

Returns:

```json
{
  "filename":"notes.md",
  "storageFilename":"notes.md.enc",
  "mime":"text/markdown",
  "encrypted":true,
  "text":"# Notes"
}
```

### `PUT /api/files/{id}/text`

Body: `{"text":"updated UTF-8 content"}`. JSON must parse successfully. Plain files are atomically replaced; encrypted files are re-encrypted before atomic replacement. Returns `204`.

## Encryption-state conversion

### `POST /api/files/{id}/transform`

Toggles one file:

- ordinary file → self-contained `.enc` container;
- authenticated container → ordinary file using its internal filename.

The operation refuses to overwrite an existing destination, rebuilds the index, and returns `204`.

## Static frontend

Non-API paths fall back to the embedded React application. API routes never expose arbitrary filesystem paths or directory serving.
