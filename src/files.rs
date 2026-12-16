#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FilePage {
    pub(crate) items: Vec<FileItem>,
    pub(crate) page: usize,
    pub(crate) page_size: usize,
    pub(crate) total: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PageQuery {
    pub(crate) page: Option<usize>,
    pub(crate) page_size: Option<usize>,
    pub(crate) sort: Option<String>,
    pub(crate) q: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Ids {
    pub(crate) ids: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct ConflictRequest {
    pub(crate) filenames: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConflictResponse {
    pub(crate) conflicts: Vec<String>,
    pub(crate) conflict_indices: Vec<usize>,
}

#[derive(Deserialize)]
pub(crate) struct UploadQuery {
    pub(crate) conflict: Option<String>,
    pub(crate) destination: Option<String>,
    pub(crate) hide_filenames: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct MoveRequest {
    pub(crate) ids: Vec<String>,
    pub(crate) destination: String,
}

pub(crate) async fn files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.master_key.read().await.is_none() {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    }
    let mut all: Vec<FileItem> = state
        .cache
        .read()
        .await
        .values()
        .map(|entry| entry.item.clone())
        .collect();
    if let Some(query) =
        q.q.as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        let query = query.to_lowercase();
        all.retain(|item| item.filename.to_lowercase().contains(&query));
    }
    match q.sort.as_deref() {
        Some("newest") => all.sort_by_key(|i| std::cmp::Reverse(i.imported_ms)),
        Some("size") => all.sort_by_key(|i| std::cmp::Reverse(i.size)),
        Some("type") => all.sort_by(|a, b| a.mime.cmp(&b.mime).then(a.filename.cmp(&b.filename))),
        _ => all.sort_by_key(|i| i.filename.to_lowercase()),
    }
    let total = all.len();
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(40).clamp(1, 200);
    let start = (page - 1).saturating_mul(page_size).min(total);
    let items = all.into_iter().skip(start).take(page_size).collect();
    Json(FilePage {
        items,
        page,
        page_size,
        total,
    })
    .into_response()
}

pub(crate) async fn conflicts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FolderQuery>,
    Json(body): Json<ConflictRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let folder = match query.path.as_deref() {
        Some(path) => match resolve_folder(&state.folder, path) {
            Ok(path) => path,
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid folder").into_response(),
        },
        None => state.active_folder.read().await.clone(),
    };
    let hide_filenames = query.hide_filenames.unwrap_or(state.hide_filenames);
    let mut seen = HashSet::new();
    let mut conflicts = Vec::new();
    let mut conflict_indices = Vec::new();
    for (index, requested_name) in body.filenames.into_iter().enumerate() {
        let name = safe_name(&requested_name);
        if !seen.insert(name.to_lowercase())
            || storage_path(&folder, &name, hide_filenames).exists()
        {
            conflicts.push(name);
            conflict_indices.push(index);
        }
    }
    Json(ConflictResponse {
        conflicts,
        conflict_indices,
    })
    .into_response()
}

pub(crate) async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    mut multipart: Multipart,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    if state.master_key.read().await.is_none() {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    }
    let Some(root) = active_key(&state).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "vault key is unavailable",
        )
            .into_response();
    };
    let folder = match query.destination.as_deref() {
        Some(path) => match resolve_folder(&state.folder, path) {
            Ok(path) => path,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "invalid destination folder").into_response()
            }
        },
        None => state.active_folder.read().await.clone(),
    };
    let hide_filenames = query.hide_filenames.unwrap_or(state.hide_filenames);
    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown");
    info!(content_length, folder = %folder.display(), "upload request started");
    let mut count = 0usize;
    let mut video_thumbnails: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pdf_thumbnails: HashMap<String, Vec<u8>> = HashMap::new();
    let mut video_contact_sheets: HashMap<String, Vec<u8>> = HashMap::new();
    let mut video_info: HashMap<String, VideoInfo> = HashMap::new();
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                warn!(%error, "multipart upload parsing failed");
                return (StatusCode::BAD_REQUEST, "invalid multipart upload").into_response();
            }
        };
        if field.name() == Some("video_info") {
            let filename = safe_name(field.file_name().unwrap_or("file"));
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(_) => {
                    return (StatusCode::BAD_REQUEST, "invalid video metadata").into_response()
                }
            };
            if bytes.len() <= 1024 {
                if let Ok(info) = serde_json::from_slice::<VideoInfo>(&bytes) {
                    if info.width > 0
                        && info.height > 0
                        && info.width <= 65535
                        && info.height <= 65535
                        && info.duration_seconds.is_finite()
                        && info.duration_seconds > 0.0
                    {
                        video_info.insert(filename, info);
                    }
                }
            }
            continue;
        }
        if matches!(
            field.name(),
            Some("video_thumbnail" | "video_contact_sheet" | "pdf_thumbnail")
        ) {
            let kind = field.name().unwrap_or_default().to_owned();
            let filename = safe_name(field.file_name().unwrap_or("file"));
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    warn!(%error, %filename, "video preview upload read failed");
                    return (StatusCode::BAD_REQUEST, "invalid video preview upload")
                        .into_response();
                }
            };
            let limit = if kind == "video_thumbnail" || kind == "pdf_thumbnail" {
                256 * 1024
            } else {
                1024 * 1024
            };
            if bytes.len() <= limit && image::load_from_memory(&bytes).is_ok() {
                if kind == "pdf_thumbnail" {
                    pdf_thumbnails.insert(filename, bytes.to_vec());
                } else if kind == "video_thumbnail" {
                    video_thumbnails.insert(filename, bytes.to_vec());
                } else {
                    video_contact_sheets.insert(filename, bytes.to_vec());
                }
            }
            continue;
        }
        if field.name() != Some("files") {
            continue;
        }
        let requested_name = safe_name(field.file_name().unwrap_or("file"));
        if query.conflict.as_deref() == Some("skip")
            && storage_path(&folder, &requested_name, hide_filenames).exists()
        {
            continue;
        }
        let overwrite = query.conflict.as_deref() == Some("overwrite");
        let (path, name) = destination_path(&folder, &requested_name, hide_filenames, overwrite);
        let mime = field.content_type().map(str::to_owned).unwrap_or_else(|| {
            mime_guess::from_path(&name)
                .first_or_octet_stream()
                .to_string()
        });
        let data = match field.bytes().await {
            Ok(data) => data,
            Err(error) => {
                warn!(%error, filename = %requested_name, "file upload body read failed");
                return (StatusCode::BAD_REQUEST, "invalid file upload").into_response();
            }
        };
        let browser_thumbnail = video_thumbnails.remove(&requested_name);
        let pdf_thumbnail = pdf_thumbnails.remove(&requested_name);
        let browser_contact_sheet = video_contact_sheets.remove(&requested_name);
        let meta = Metadata {
            filename: name.clone(),
            mime: mime.clone(),
            size: data.len() as u64,
            imported_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            thumbnail_jpeg: if privater::threemf::is_3mf(&requested_name) {
                privater::threemf::thumbnail(std::io::Cursor::new(&data))
            } else if mime.starts_with("image/") {
                make_thumbnail(&data)
            } else if mime.starts_with("video/") {
                browser_thumbnail
            } else if mime == "application/pdf" || requested_name.to_ascii_lowercase().ends_with(".pdf") {
                pdf_thumbnail
            } else {
                None
            },
            contact_sheet_jpeg: if mime.starts_with("video/") {
                browser_contact_sheet
            } else {
                None
            },
            video: if mime.starts_with("video/") {
                video_info.remove(&requested_name)
            } else {
                None
            },
        };
        let Ok(encrypted) = container::encrypt(&root, &meta, &data) else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "encryption failed").into_response();
        };
        let partial = folder.join(format!(".privater-{}.partial", rand::random::<u64>()));
        if std::fs::write(&partial, encrypted).is_err() {
            let _ = std::fs::remove_file(&partial);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not save encrypted file",
            )
                .into_response();
        }
        let backup = if overwrite && path.exists() {
            let backup = folder.join(format!(".privater-{}.backup", rand::random::<u64>()));
            if std::fs::rename(&path, &backup).is_err() {
                let _ = std::fs::remove_file(&partial);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not prepare existing file for replacement",
                )
                    .into_response();
            }
            Some(backup)
        } else {
            None
        };
        if std::fs::rename(&partial, &path).is_err() {
            let _ = std::fs::remove_file(&partial);
            if let Some(backup) = &backup {
                let _ = std::fs::rename(backup, &path);
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not commit encrypted file",
            )
                .into_response();
        }
        if let Some(backup) = backup {
            let _ = std::fs::remove_file(backup);
        }
        let id = id_for(&path);
        let item = FileItem {
            id: id.clone(),
            filename: meta.filename.clone(),
            storage_filename: path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("unknown.enc")
                .to_owned(),
            mime: meta.mime.clone(),
            size: meta.size,
            imported_ms: meta.imported_ms,
            has_thumbnail: meta.thumbnail_jpeg.is_some(),
            has_contact_sheet: meta.contact_sheet_jpeg.is_some(),
            decryption_failed: false,
            encrypted: true,
            video: meta.video.clone(),
        };
        state.cache.write().await.insert(
            id,
            CachedEntry {
                path: path.clone(),
                item,
                thumbnail_jpeg: meta.thumbnail_jpeg.clone(),
                contact_sheet_jpeg: meta.contact_sheet_jpeg.clone(),
                encrypted: true,
            },
        );
        count += 1;
    }
    Json(serde_json::json!({"uploaded": count})).into_response()
}

pub(crate) async fn transform_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    let Some(entry) = state.cache.read().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if entry.item.decryption_failed {
        return (StatusCode::UNPROCESSABLE_ENTITY, "decryption failed").into_response();
    }
    let folder = match entry.path.parent() {
        Some(folder) => folder,
        None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let result: Result<PathBuf> = if entry.encrypted {
        decrypted(&state, &id).await.and_then(|(metadata, bytes)| {
            let destination = folder.join(safe_name(&metadata.filename));
            anyhow::ensure!(!destination.exists(), "destination already exists");
            std::fs::write(&destination, bytes)?;
            if let Err(error) = std::fs::remove_file(&entry.path) {
                let _ = std::fs::remove_file(&destination);
                return Err(error.into());
            }
            Ok(destination)
        })
    } else {
        (|| {
            let bytes = std::fs::read(&entry.path)?;
            let metadata = Metadata {
                filename: entry.item.filename.clone(),
                mime: entry.item.mime.clone(),
                size: bytes.len() as u64,
                imported_ms: entry.item.imported_ms,
                thumbnail_jpeg: entry.thumbnail_jpeg.clone(),
                contact_sheet_jpeg: entry.contact_sheet_jpeg.clone(),
                video: if entry.item.mime.starts_with("video/") {
                    probe_video_info(&entry.path)
                } else {
                    None
                },
            };
            let destination = storage_path(folder, &metadata.filename, state.hide_filenames);
            anyhow::ensure!(!destination.exists(), "destination already exists");
            let encrypted = container::encrypt(&root, &metadata, &bytes)?;
            std::fs::write(&destination, encrypted)?;
            if let Err(error) = std::fs::remove_file(&entry.path) {
                let _ = std::fs::remove_file(&destination);
                return Err(error.into());
            }
            Ok(destination)
        })()
    };
    match result {
        Ok(destination) => {
            if let Err(error) = replace_index(&state, &root).await {
                warn!(%error, "file transformed but index refresh failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "file changed; refresh failed",
                )
                    .into_response();
            }
            info!(source = %entry.path.display(), destination = %destination.display(), encrypted = !entry.encrypted, "file encryption state changed");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) if error.to_string().contains("destination already exists") => (
            StatusCode::CONFLICT,
            "a file with the destination name already exists",
        )
            .into_response(),
        Err(error) => {
            warn!(file = %entry.path.display(), %error, "could not change file encryption state");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not change encryption state",
            )
                .into_response()
        }
    }
}

pub(crate) async fn thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let Some(entry) = state.cache.read().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(bytes) = entry.thumbnail_jpeg {
        return bytes_response(bytes, "image/jpeg", None);
    }
    if !privater::threemf::is_3mf(&entry.item.filename) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let key = state.master_key.read().await;
    let Some(root) = key.as_ref() else { return StatusCode::LOCKED.into_response(); };
    let thumbnail = if entry.encrypted {
        std::fs::read(&entry.path).ok().and_then(|bytes| container::decrypt(root, &bytes).ok()).and_then(|(_, plaintext)| {
            let plaintext = Zeroizing::new(plaintext);
            privater::threemf::thumbnail(std::io::Cursor::new(&*plaintext))
        })
    } else {
        std::fs::File::open(&entry.path).ok().and_then(privater::threemf::thumbnail)
    };
    if let Some(bytes) = thumbnail {
        if let Some(cached) = state.cache.write().await.get_mut(&id) {
            if cached.path == entry.path { cached.thumbnail_jpeg = Some(bytes.clone()); cached.item.has_thumbnail = true; }
        }
        bytes_response(bytes, "image/jpeg", None)
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}
pub(crate) async fn contact_sheet(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    state
        .cache
        .read()
        .await
        .get(&id)
        .and_then(|entry| entry.contact_sheet_jpeg.clone())
        .map(|bytes| bytes_response(bytes, "image/jpeg", None))
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}
pub(crate) async fn content(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    match decrypted(&state, &id).await {
        Ok((m, b)) => bytes_response(b, &m.mime, None),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn download_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    match decrypted(&state, &id).await {
        Ok((m, b)) => bytes_response(
            b,
            "application/octet-stream",
            Some(&format!(
                "attachment; filename*=UTF-8''{}",
                url_encode(&m.filename)
            )),
        ),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
pub(crate) async fn delete_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    delete_ids(&state, &headers, &[id]).await
}
pub(crate) async fn delete_many(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(ids): Json<Ids>,
) -> Response {
    delete_ids(&state, &headers, &ids.ids).await
}
pub(crate) async fn delete_ids(state: &AppState, headers: &HeaderMap, ids: &[String]) -> Response {
    if !authorized(headers, state) {
        return unauthorized();
    }
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    info!(requested = ids.len(), "batch deletion started");
    let mut deleted = 0usize;
    let mut failures = Vec::new();
    for id in ids {
        // Drop the read guard before acquiring the write guard below.
        let path = {
            state
                .cache
                .read()
                .await
                .get(id)
                .map(|entry| entry.path.clone())
        };
        match path {
            Some(path) => match std::fs::remove_file(&path) {
                Ok(()) => {
                    state.cache.write().await.remove(id);
                    deleted += 1;
                }
                Err(error) => {
                    warn!(file = %path.display(), %error, "could not delete encrypted file");
                    failures.push(format!("{}: {error}", path.display()));
                }
            },
            None => {
                warn!(file_id = %id, "delete requested for an unknown file");
                failures.push(format!("unknown file id: {id}"));
            }
        }
    }
    info!(
        requested = ids.len(),
        deleted,
        failed = failures.len(),
        "batch deletion completed"
    );
    Json(serde_json::json!({
        "requested": ids.len(),
        "deleted": deleted,
        "failed": failures.len(),
        "errors": failures,
    }))
    .into_response()
}

pub(crate) async fn move_many(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MoveRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    let destination = match resolve_folder(&state.folder, &request.destination) {
        Ok(path) => path,
        Err(error) => {
            warn!(%error, destination = %request.destination, "invalid move destination");
            return (StatusCode::BAD_REQUEST, "invalid destination folder").into_response();
        }
    };
    let active_folder = state.active_folder.read().await.clone();
    if destination == active_folder {
        return (StatusCode::BAD_REQUEST, "files are already in this folder").into_response();
    }

    info!(requested = request.ids.len(), destination = %destination.display(), "batch move started");
    let mut moved = 0usize;
    let mut failures = Vec::new();
    for id in &request.ids {
        let source = {
            state
                .cache
                .read()
                .await
                .get(id)
                .map(|entry| entry.path.clone())
        };
        let Some(source) = source else {
            warn!(file_id = %id, "move requested for an unknown file");
            failures.push(format!("unknown file id: {id}"));
            continue;
        };
        let Some(filename) = source.file_name() else {
            failures.push(format!("invalid source path: {}", source.display()));
            continue;
        };
        let target = destination.join(filename);
        if target.exists() {
            warn!(source = %source.display(), target = %target.display(), "move destination already exists");
            failures.push(format!("{} already exists", target.display()));
            continue;
        }
        match std::fs::rename(&source, &target) {
            Ok(()) => {
                state.cache.write().await.remove(id);
                moved += 1;
            }
            Err(error) => {
                warn!(source = %source.display(), target = %target.display(), %error, "could not move encrypted file");
                failures.push(format!("{}: {error}", source.display()));
            }
        }
    }
    info!(
        requested = request.ids.len(),
        moved,
        failed = failures.len(),
        "batch move completed"
    );
    Json(serde_json::json!({
        "requested": request.ids.len(),
        "moved": moved,
        "failed": failures.len(),
        "errors": failures,
    }))
    .into_response()
}

pub(crate) async fn download_many(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(ids): Json<Ids>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    let folder = state.active_folder.read().await.clone();
    let selected: Vec<PathBuf> = if ids.ids.is_empty() {
        candidates(&folder)
    } else {
        ids.ids
            .iter()
            .filter_map(|id| find_by_id(&folder, id))
            .collect()
    };
    let mut cursor = Cursor::new(Vec::new());
    let result: Result<()> = (|| {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut used = HashMap::<String, usize>::new();
        for path in selected {
            let raw = std::fs::read(&path)?;
            let (meta, bytes) = if is_encrypted_path(&path) {
                let Ok(value) = container::decrypt(&root, &raw) else {
                    continue;
                };
                value
            } else {
                let filename = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("file")
                    .to_owned();
                let mime = mime_guess::from_path(&path)
                    .first_or_octet_stream()
                    .to_string();
                (
                    Metadata {
                        filename,
                        mime,
                        size: raw.len() as u64,
                        imported_ms: 0,
                        thumbnail_jpeg: None,
                        contact_sheet_jpeg: None,
                        video: None,
                    },
                    raw,
                )
            };
            let base = safe_name(&meta.filename);
            let n = used.entry(base.clone()).or_default();
            *n += 1;
            let name = if *n == 1 {
                base
            } else {
                format!("{} ({})", base, *n)
            };
            zip.start_file(name, opts)?;
            zip.write_all(&bytes)?;
        }
        zip.finish()?;
        Ok(())
    })();
    match result {
        Ok(()) => bytes_response(
            cursor.into_inner(),
            "application/zip",
            Some("attachment; filename=privater-export.zip"),
        ),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "archive failed").into_response(),
    }
}
