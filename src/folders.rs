#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

#[derive(Deserialize)]
pub(crate) struct FolderQuery {
    pub(crate) path: Option<String>,
    pub(crate) hide_filenames: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct ChangeFolderRequest {
    pub(crate) path: String,
}

#[derive(Deserialize)]
pub(crate) struct CreateFolderRequest {
    pub(crate) parent: String,
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct FolderMetadataUpdate {
    pub(crate) title: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct FolderMetadata {
    pub(crate) title: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FolderEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FolderPage {
    pub(crate) path: String,
    pub(crate) parent: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) folders: Vec<FolderEntry>,
}

pub(crate) fn relative_folder(root: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(root)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn resolve_folder(root: &Path, relative: &str) -> Result<PathBuf> {
    let candidate = root.join(relative).canonicalize()?;
    anyhow::ensure!(
        candidate.is_dir() && candidate.starts_with(root),
        "folder is outside the vault root"
    );
    Ok(candidate)
}

pub(crate) fn read_folder_title(folder: &Path, root: &[u8; 32]) -> Option<String> {
    let bytes = std::fs::read(folder.join(FOLDER_META_FILENAME)).ok()?;
    let (_, plaintext) = container::decrypt(root, &bytes).ok()?;
    let metadata: FolderMetadata = serde_json::from_slice(&plaintext).ok()?;
    let title = metadata.title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

pub(crate) fn save_folder_title(folder: &Path, root: &[u8; 32], title: &str) -> Result<()> {
    let title = title.trim();
    anyhow::ensure!(title.chars().count() <= 200, "title is too long");
    let plaintext = serde_json::to_vec(&FolderMetadata {
        title: title.to_owned(),
    })?;
    let metadata = Metadata {
        filename: FOLDER_META_FILENAME.to_owned(),
        mime: "application/json".to_owned(),
        size: plaintext.len() as u64,
        imported_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        thumbnail_jpeg: None,
        contact_sheet_jpeg: None,
        video: None,
    };
    let encrypted = container::encrypt(root, &metadata, &plaintext)?;
    let path = folder.join(FOLDER_META_FILENAME);
    if path.exists() {
        atomic_replace(&path, &encrypted)
    } else {
        let partial = folder.join(format!(".privater-{}.partial", rand::random::<u64>()));
        std::fs::write(&partial, encrypted)?;
        if let Err(error) = std::fs::rename(&partial, &path) {
            let _ = std::fs::remove_file(partial);
            return Err(error.into());
        }
        Ok(())
    }
}

pub(crate) async fn folders(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FolderQuery>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let base = match query.path.as_deref() {
        Some(path) => match resolve_folder(&state.folder, path) {
            Ok(path) => path,
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid folder").into_response(),
        },
        None => state.active_folder.read().await.clone(),
    };
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    let mut entries = Vec::new();
    if let Ok(read) = std::fs::read_dir(&base) {
        for entry in read.flatten() {
            let Ok(path) = entry.path().canonicalize() else {
                continue;
            };
            if path.is_dir() && path.starts_with(state.folder.as_ref()) {
                if let Some(name) = path.file_name().and_then(|value| value.to_str()) {
                    entries.push(FolderEntry {
                        name: name.to_owned(),
                        path: relative_folder(&state.folder, &path),
                        title: read_folder_title(&path, &root),
                    });
                }
            }
        }
    }
    entries.sort_by_key(|entry| entry.name.to_lowercase());
    let relative = relative_folder(&state.folder, &base);
    let parent = base
        .parent()
        .filter(|parent| parent.starts_with(state.folder.as_ref()))
        .map(|parent| relative_folder(&state.folder, parent));
    Json(FolderPage {
        path: relative,
        parent,
        title: read_folder_title(&base, &root),
        folders: entries,
    })
    .into_response()
}

pub(crate) async fn update_folder_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<FolderMetadataUpdate>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return (StatusCode::FORBIDDEN, "vault is read-only").into_response();
    }
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    let folder = state.active_folder.read().await.clone();
    match save_folder_title(&folder, &root, &body.title) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) if error.to_string() == "title is too long" => {
            (StatusCode::BAD_REQUEST, error.to_string()).into_response()
        }
        Err(error) => {
            warn!(%error, "folder metadata save failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "folder metadata save failed",
            )
                .into_response()
        }
    }
}

pub(crate) async fn create_folder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateFolderRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return (StatusCode::FORBIDDEN, "vault is read-only").into_response();
    }
    if state.master_key.read().await.is_none() {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    }
    let name = body.name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.chars().count() > 200
        || name.contains(['/', '\\'])
        || name.chars().any(|value| value.is_control())
    {
        return (StatusCode::BAD_REQUEST, "invalid folder name").into_response();
    }
    let parent = match resolve_folder(&state.folder, &body.parent) {
        Ok(path) => path,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid parent folder").into_response(),
    };
    let destination = parent.join(name);
    if destination.exists() {
        return if destination.is_dir() {
            StatusCode::NO_CONTENT.into_response()
        } else {
            (StatusCode::CONFLICT, "a file with this name already exists").into_response()
        };
    }
    match std::fs::create_dir(&destination) {
        Ok(()) => {
            info!(folder = %destination.display(), "folder created");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            warn!(folder = %destination.display(), %error, "folder creation failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "folder creation failed").into_response()
        }
    }
}

pub(crate) async fn change_folder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ChangeFolderRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    let folder = match resolve_folder(&state.folder, &body.path) {
        Ok(path) => path,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid folder").into_response(),
    };
    if replace_index_at(&state, folder.clone(), &root)
        .await
        .is_err()
    {
        return (
            StatusCode::UNAUTHORIZED,
            "folder could not be unlocked with this passphrase and salt",
        )
            .into_response();
    }
    *state.active_folder.write().await = folder;
    StatusCode::NO_CONTENT.into_response()
}
