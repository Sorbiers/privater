use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use clap::Parser;
use image::ImageFormat;
use privater::container::{self, Metadata};
use privater::video::{cached_video_previews, video_previews_from_bytes};
use rand::{distr::Alphanumeric, Rng};
use rayon::prelude::*;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::RwLock};
use tower_http::{catch_panic::CatchPanicLayer, trace::TraceLayer};
use tracing::{info, warn};
use zeroize::Zeroizing;
use zip::{write::SimpleFileOptions, ZipWriter};

#[derive(Debug, Parser)]
#[command(version, about = "Local-first encrypted file gallery")]
struct Cli {
    /// Folder containing self-contained Privater .enc files.
    folder: PathBuf,
    /// User-supplied vault salt. The same value is required to open the files later.
    #[arg(long)]
    salt: String,
    /// IP interface to bind. Non-loopback values expose Privater to the LAN.
    #[arg(long, default_value = "127.0.0.1")]
    address: IpAddr,
    /// TCP port. Use 0 to let the operating system choose an available port.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Do not open the web application automatically.
    #[arg(long)]
    no_open: bool,
    /// Disable uploads and deletion.
    #[arg(long)]
    read_only: bool,

    /// Store files under deterministic hashed names instead of visible original names.
    #[arg(long)]
    hide_filenames: bool,
}

#[derive(Clone)]
struct AppState {
    folder: Arc<PathBuf>,
    active_folder: Arc<RwLock<PathBuf>>,
    read_only: bool,
    hide_filenames: bool,
    token: Arc<String>,
    salt: Arc<Zeroizing<String>>,
    master_key: Arc<RwLock<Option<Zeroizing<[u8; 32]>>>>,
    cache: Arc<RwLock<HashMap<String, CachedEntry>>>,
}

#[derive(Clone)]
struct CachedEntry {
    path: PathBuf,
    item: FileItem,
    thumbnail_jpeg: Option<Vec<u8>>,
    contact_sheet_jpeg: Option<Vec<u8>>,
    encrypted: bool,
}

#[derive(Embed)]
#[folder = "frontend/dist"]
struct Frontend;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    locked: bool,
    read_only: bool,
    vault_name: String,
    folder_title: Option<String>,
}

#[derive(Deserialize)]
struct UnlockRequest {
    passphrase: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct FileItem {
    id: String,
    filename: String,
    storage_filename: String,
    mime: String,
    size: u64,
    imported_ms: u64,
    has_thumbnail: bool,
    has_contact_sheet: bool,
    decryption_failed: bool,
    encrypted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FilePage {
    items: Vec<FileItem>,
    page: usize,
    page_size: usize,
    total: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageQuery {
    page: Option<usize>,
    page_size: Option<usize>,
    sort: Option<String>,
    q: Option<String>,
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct ConflictRequest {
    filenames: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConflictResponse {
    conflicts: Vec<String>,
    conflict_indices: Vec<usize>,
}

#[derive(Deserialize)]
struct UploadQuery {
    conflict: Option<String>,
    destination: Option<String>,
    hide_filenames: Option<bool>,
}

#[derive(Deserialize)]
struct FolderQuery {
    path: Option<String>,
    hide_filenames: Option<bool>,
}

#[derive(Deserialize)]
struct ChangeFolderRequest {
    path: String,
}

#[derive(Deserialize)]
struct CreateFolderRequest {
    parent: String,
    name: String,
}

#[derive(Deserialize)]
struct FolderMetadataUpdate {
    title: String,
}

#[derive(Serialize, Deserialize)]
struct FolderMetadata {
    title: String,
}

#[derive(Deserialize)]
struct MoveRequest {
    ids: Vec<String>,
    destination: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TextFileResponse {
    filename: String,
    storage_filename: String,
    mime: String,
    encrypted: bool,
    text: String,
}

#[derive(Deserialize)]
struct TextFileUpdate {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderEntry {
    name: String,
    path: String,
    title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderPage {
    path: String,
    parent: Option<String>,
    title: Option<String>,
    folders: Vec<FolderEntry>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let log_filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "privater=info".to_owned());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(log_filter))
        .init();
    let cli = Cli::parse();
    anyhow::ensure!(!cli.salt.is_empty(), "salt is required");
    let folder = cli
        .folder
        .canonicalize()
        .with_context(|| format!("vault folder does not exist: {}", cli.folder.display()))?;
    anyhow::ensure!(folder.is_dir(), "vault path is not a directory");
    if !cli.address.is_loopback() {
        warn!(address = %cli.address, "LAN ACCESS ENABLED: use only on a trusted network");
    }
    let token: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let state = AppState {
        folder: Arc::new(folder.clone()),
        active_folder: Arc::new(RwLock::new(folder)),
        read_only: cli.read_only,
        hide_filenames: cli.hide_filenames,
        token: Arc::new(token.clone()),
        salt: Arc::new(Zeroizing::new(cli.salt)),
        master_key: Arc::new(RwLock::new(None)),
        cache: Arc::new(RwLock::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/api/status", get(status))
        .route("/api/unlock", post(unlock))
        .route("/api/lock", post(lock))
        .route("/api/refresh", post(refresh))
        .route("/api/folders", get(folders))
        .route("/api/folders/create", post(create_folder))
        .route("/api/folders/metadata", post(update_folder_metadata))
        .route("/api/folders/change", post(change_folder))
        .route("/api/files", get(files).post(upload))
        .route("/api/files/conflicts", post(conflicts))
        .route("/api/files/download", post(download_many))
        .route("/api/files/delete", post(delete_many))
        .route("/api/files/move", post(move_many))
        .route("/api/files/{id}/thumbnail", get(thumbnail))
        .route("/api/files/{id}/contact-sheet", get(contact_sheet))
        .route("/api/files/{id}/content", get(content))
        .route("/api/files/{id}/download", get(download_one))
        .route("/api/files/{id}/text", get(text_get).put(text_put))
        .route("/api/files/{id}/transform", post(transform_file))
        .route("/api/files/{id}", delete(delete_one))
        .fallback(get(frontend))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());
    let listener = TcpListener::bind((cli.address, cli.port))
        .await
        .context("failed to bind HTTP server")?;
    let bound = listener.local_addr()?;
    let url = format!("http://{bound}/?token={token}");
    info!(%bound, "Privater started");
    if !cli.no_open {
        if let Err(error) = webbrowser::open(&url) {
            warn!(%error, "could not open browser");
        }
    }
    println!("Privater: {url}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server failed")
}

fn authorized(headers: &HeaderMap, state: &AppState) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|v| v == state.token.as_str())
}

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
}
fn safe_name(name: &str) -> String {
    let leaf = Path::new(name)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("file");
    let cleaned: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.trim_matches(['.', ' ']).is_empty() {
        "file".into()
    } else {
        cleaned
    }
}
fn id_for(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("{:x}", Sha256::digest(name.as_bytes()))
}
const FOLDER_META_FILENAME: &str = ".meta.json.enc";

fn candidates(folder: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && !p
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(".privater-") || name == FOLDER_META_FILENAME
                    })
        })
        .collect()
}
fn is_encrypted_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("enc"))
}
fn find_by_id(folder: &Path, id: &str) -> Option<PathBuf> {
    candidates(folder).into_iter().find(|p| id_for(p) == id)
}
async fn active_key(state: &AppState) -> Option<Zeroizing<[u8; 32]>> {
    state
        .master_key
        .read()
        .await
        .as_ref()
        .map(|key| Zeroizing::new(**key))
}

fn index_vault(folder: &Path, root: &[u8; 32]) -> Result<HashMap<String, CachedEntry>> {
    let paths = candidates(folder);
    let threads = std::thread::available_parallelism()
        .map_or(2, |count| count.get())
        .clamp(1, 4);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?;
    let entries: Vec<(String, CachedEntry)> = pool.install(|| {
        paths
            .par_iter()
            .map(|path| {
                let id = id_for(path);
                let encrypted = is_encrypted_path(path);
                if !encrypted {
                    let file_metadata = std::fs::metadata(path).ok();
                    let size = file_metadata.as_ref().map_or(0, |value| value.len());
                    let imported_ms = file_metadata
                        .as_ref()
                        .and_then(|value| value.modified().ok())
                        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |value| value.as_millis() as u64);
                    let filename = path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("file")
                        .to_owned();
                    let mime = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();
                    let video_previews = if mime.starts_with("video/") {
                        path.parent().and_then(|folder| {
                            cached_video_previews(path, &folder.join(".privater-cache"))
                        })
                    } else {
                        None
                    };
                    let thumbnail_jpeg = if mime.starts_with("image/") {
                        std::fs::read(path)
                            .ok()
                            .and_then(|bytes| make_thumbnail(&bytes))
                    } else {
                        video_previews
                            .as_ref()
                            .map(|preview| preview.thumbnail_jpeg.clone())
                    };
                    let contact_sheet_jpeg =
                        video_previews.map(|preview| preview.contact_sheet_jpeg);
                    return (
                        id.clone(),
                        CachedEntry {
                            path: path.clone(),
                            item: FileItem {
                                id,
                                filename: filename.clone(),
                                storage_filename: filename,
                                mime,
                                size,
                                imported_ms,
                                has_thumbnail: thumbnail_jpeg.is_some(),
                                has_contact_sheet: contact_sheet_jpeg.is_some(),
                                decryption_failed: false,
                                encrypted: false,
                            },
                            thumbnail_jpeg,
                            contact_sheet_jpeg,
                            encrypted: false,
                        },
                    );
                }
                let metadata = std::fs::read(path)
                    .ok()
                    .and_then(|bytes| container::decrypt_metadata(root, &bytes).ok());
                let (item, thumbnail_jpeg, contact_sheet_jpeg) = if let Some(metadata) = metadata {
                    (
                        FileItem {
                            id: id.clone(),
                            filename: metadata.filename,
                            storage_filename: path
                                .file_name()
                                .and_then(|value| value.to_str())
                                .unwrap_or("unknown.enc")
                                .to_owned(),
                            mime: metadata.mime,
                            size: metadata.size,
                            imported_ms: metadata.imported_ms,
                            has_thumbnail: metadata.thumbnail_jpeg.is_some(),
                            has_contact_sheet: metadata.contact_sheet_jpeg.is_some(),
                            decryption_failed: false,
                            encrypted: true,
                        },
                        metadata.thumbnail_jpeg,
                        metadata.contact_sheet_jpeg,
                    )
                } else {
                    let file_metadata = std::fs::metadata(path).ok();
                    let imported_ms = file_metadata
                        .as_ref()
                        .and_then(|value| value.modified().ok())
                        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |value| value.as_millis() as u64);
                    (
                        FileItem {
                            id: id.clone(),
                            filename: path
                                .file_name()
                                .and_then(|value| value.to_str())
                                .unwrap_or("unreadable.enc")
                                .to_owned(),
                            storage_filename: path
                                .file_name()
                                .and_then(|value| value.to_str())
                                .unwrap_or("unreadable.enc")
                                .to_owned(),
                            mime: "application/x-privater-unreadable".to_owned(),
                            size: file_metadata.map_or(0, |value| value.len()),
                            imported_ms,
                            has_thumbnail: false,
                            has_contact_sheet: false,
                            decryption_failed: true,
                            encrypted: true,
                        },
                        None,
                        None,
                    )
                };
                (
                    id,
                    CachedEntry {
                        path: path.clone(),
                        item,
                        thumbnail_jpeg,
                        contact_sheet_jpeg,
                        encrypted: true,
                    },
                )
            })
            .collect()
    });
    let cache: HashMap<String, CachedEntry> = entries.into_iter().collect();
    Ok(cache)
}

async fn replace_index(state: &AppState, root: &[u8; 32]) -> Result<()> {
    let folder = state.active_folder.read().await.clone();
    replace_index_at(state, folder, root).await
}

async fn replace_index_at(state: &AppState, folder: PathBuf, root: &[u8; 32]) -> Result<()> {
    let root = *root;
    let indexed_folder = folder.clone();
    let cache = tokio::task::spawn_blocking(move || index_vault(&folder, &root)).await??;
    let failed = cache
        .values()
        .filter(|entry| entry.item.decryption_failed)
        .count();
    info!(folder = %indexed_folder.display(), files = cache.len(), failed, "vault index rebuilt");
    *state.cache.write().await = cache;
    Ok(())
}

async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let folder = state.active_folder.read().await;
    let vault_name = folder
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("vault")
        .to_owned();
    let folder_title = state
        .master_key
        .read()
        .await
        .as_ref()
        .and_then(|root| read_folder_title(&folder, root));
    Json(Status {
        locked: state.master_key.read().await.is_none(),
        read_only: state.read_only,
        vault_name,
        folder_title,
    })
    .into_response()
}

async fn unlock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UnlockRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if body.passphrase.is_empty() {
        return (StatusCode::BAD_REQUEST, "passphrase is required").into_response();
    }
    let root = match container::derive_master_key(&body.passphrase, &state.salt) {
        Ok(root) => root,
        Err(_) => return (StatusCode::UNAUTHORIZED, "unlock failed").into_response(),
    };
    if replace_index(&state, &root).await.is_err() {
        return (StatusCode::UNAUTHORIZED, "unlock failed").into_response();
    }
    *state.master_key.write().await = Some(root);
    StatusCode::NO_CONTENT.into_response()
}

async fn lock(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    *state.master_key.write().await = None;
    state.cache.write().await.clear();
    StatusCode::NO_CONTENT.into_response()
}

async fn refresh(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let Some(root) = active_key(&state).await else {
        return (StatusCode::LOCKED, "vault is locked").into_response();
    };
    match replace_index(&state, &root).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "refresh failed").into_response(),
    }
}

fn relative_folder(root: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(root)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .replace('\\', "/")
}

fn resolve_folder(root: &Path, relative: &str) -> Result<PathBuf> {
    let candidate = root.join(relative).canonicalize()?;
    anyhow::ensure!(
        candidate.is_dir() && candidate.starts_with(root),
        "folder is outside the vault root"
    );
    Ok(candidate)
}

fn read_folder_title(folder: &Path, root: &[u8; 32]) -> Option<String> {
    let bytes = std::fs::read(folder.join(FOLDER_META_FILENAME)).ok()?;
    let (_, plaintext) = container::decrypt(root, &bytes).ok()?;
    let metadata: FolderMetadata = serde_json::from_slice(&plaintext).ok()?;
    let title = metadata.title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

fn save_folder_title(folder: &Path, root: &[u8; 32], title: &str) -> Result<()> {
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

async fn folders(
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

async fn update_folder_metadata(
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

async fn create_folder(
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

async fn change_folder(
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

async fn files(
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

fn make_thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    let image = image::load_from_memory(bytes).ok()?;
    if image.width() as u64 * image.height() as u64 > 100_000_000 {
        return None;
    }
    let thumb = image.thumbnail(640, 480);
    let mut out = Cursor::new(Vec::new());
    thumb.write_to(&mut out, ImageFormat::Jpeg).ok()?;
    Some(out.into_inner())
}

async fn conflicts(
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

async fn upload(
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
    let mut video_contact_sheets: HashMap<String, Vec<u8>> = HashMap::new();
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                warn!(%error, "multipart upload parsing failed");
                return (StatusCode::BAD_REQUEST, "invalid multipart upload").into_response();
            }
        };
        if matches!(
            field.name(),
            Some("video_thumbnail" | "video_contact_sheet")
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
            let limit = if kind == "video_thumbnail" {
                256 * 1024
            } else {
                1024 * 1024
            };
            if bytes.len() <= limit && image::load_from_memory(&bytes).is_ok() {
                if kind == "video_thumbnail" {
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
        let browser_contact_sheet = video_contact_sheets.remove(&requested_name);
        let ffmpeg_previews = if mime.starts_with("video/")
            && (browser_thumbnail.is_none() || browser_contact_sheet.is_none())
        {
            let previews = video_previews_from_bytes(&data);
            if previews.is_some() {
                info!(filename = %requested_name, "generated missing upload preview with ffmpeg");
            } else {
                warn!(filename = %requested_name, "browser preview missing and ffmpeg fallback failed");
            }
            previews
        } else {
            None
        };
        let meta = Metadata {
            filename: name.clone(),
            mime: mime.clone(),
            size: data.len() as u64,
            imported_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            thumbnail_jpeg: if mime.starts_with("image/") {
                make_thumbnail(&data)
            } else if mime.starts_with("video/") {
                browser_thumbnail.or_else(|| {
                    ffmpeg_previews
                        .as_ref()
                        .map(|preview| preview.thumbnail_jpeg.clone())
                })
            } else {
                None
            },
            contact_sheet_jpeg: if mime.starts_with("video/") {
                browser_contact_sheet
                    .or_else(|| ffmpeg_previews.map(|preview| preview.contact_sheet_jpeg))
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

fn storage_path(folder: &Path, name: &str, hide_filenames: bool) -> PathBuf {
    if hide_filenames {
        let normalized = name.to_lowercase();
        let digest = format!("{:x}", Sha256::digest(normalized.as_bytes()));
        folder.join(format!("{}.enc", &digest[..24]))
    } else {
        folder.join(format!("{name}.enc"))
    }
}

fn destination_path(
    folder: &Path,
    name: &str,
    hide_filenames: bool,
    overwrite: bool,
) -> (PathBuf, String) {
    let first = storage_path(folder, name, hide_filenames);
    if overwrite || !first.exists() {
        return (first, name.to_owned());
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|v| v.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|v| v.to_str());
    for n in 2.. {
        let candidate = if let Some(ext) = ext {
            format!("{stem} ({n}).{ext}")
        } else {
            format!("{stem} ({n})")
        };
        let value = storage_path(folder, &candidate, hide_filenames);
        if !value.exists() {
            return (value, candidate);
        }
    }
    unreachable!()
}

async fn decrypted(state: &AppState, id: &str) -> Result<(Metadata, Vec<u8>)> {
    let entry = state
        .cache
        .read()
        .await
        .get(id)
        .cloned()
        .context("not found")?;
    let bytes = std::fs::read(&entry.path)?;
    if entry.encrypted {
        let root = active_key(state).await.context("locked")?;
        container::decrypt(&root, &bytes)
    } else {
        Ok((
            Metadata {
                filename: entry.item.filename,
                mime: entry.item.mime,
                size: entry.item.size,
                imported_ms: entry.item.imported_ms,
                thumbnail_jpeg: entry.thumbnail_jpeg,
                contact_sheet_jpeg: entry.contact_sheet_jpeg,
            },
            bytes,
        ))
    }
}

const MAX_TEXT_BYTES: usize = 5 * 1024 * 1024;

fn supported_text_file(filename: &str) -> bool {
    Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "md" | "json" | "toml" | "txt"
            )
        })
}

fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("file has no parent folder")?;
    let partial = folder.join(format!(".privater-{}.partial", rand::random::<u64>()));
    let backup = folder.join(format!(".privater-{}.backup", rand::random::<u64>()));
    std::fs::write(&partial, bytes)?;
    if let Err(error) = std::fs::rename(path, &backup) {
        let _ = std::fs::remove_file(&partial);
        return Err(error.into());
    }
    if let Err(error) = std::fs::rename(&partial, path) {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::rename(&backup, path);
        return Err(error.into());
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

async fn text_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let entry = state.cache.read().await.get(&id).cloned();
    let Some(entry) = entry else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if entry.item.decryption_failed || !supported_text_file(&entry.item.filename) {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported text file").into_response();
    }
    match decrypted(&state, &id).await {
        Ok((metadata, bytes)) if bytes.len() <= MAX_TEXT_BYTES => match String::from_utf8(bytes) {
            Ok(text) => Json(TextFileResponse {
                filename: metadata.filename,
                storage_filename: entry.item.storage_filename,
                mime: metadata.mime,
                encrypted: entry.encrypted,
                text,
            })
            .into_response(),
            Err(_) => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "text file is not UTF-8").into_response()
            }
        },
        Ok(_) => (StatusCode::PAYLOAD_TOO_LARGE, "text file exceeds 5 MiB").into_response(),
        Err(error) => {
            warn!(file = %entry.path.display(), %error, "could not open text file");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not open text file",
            )
                .into_response()
        }
    }
}

async fn text_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(update): Json<TextFileUpdate>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    if update.text.len() > MAX_TEXT_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "text file exceeds 5 MiB").into_response();
    }
    let entry = state.cache.read().await.get(&id).cloned();
    let Some(entry) = entry else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if entry.item.decryption_failed || !supported_text_file(&entry.item.filename) {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported text file").into_response();
    }
    if entry.item.filename.to_ascii_lowercase().ends_with(".json")
        && serde_json::from_str::<serde_json::Value>(&update.text).is_err()
    {
        return (StatusCode::BAD_REQUEST, "invalid JSON").into_response();
    }

    let bytes = update.text.as_bytes();
    let result: Result<()> = if entry.encrypted {
        let Some(root) = active_key(&state).await else {
            return (StatusCode::LOCKED, "vault is locked").into_response();
        };
        match std::fs::read(&entry.path)
            .and_then(|raw| container::decrypt(&root, &raw).map_err(std::io::Error::other))
        {
            Ok((mut metadata, _)) => {
                metadata.size = bytes.len() as u64;
                metadata.thumbnail_jpeg = None;
                metadata.contact_sheet_jpeg = None;
                container::encrypt(&root, &metadata, bytes)
                    .and_then(|encrypted| atomic_replace(&entry.path, &encrypted))
            }
            Err(error) => Err(error.into()),
        }
    } else {
        atomic_replace(&entry.path, bytes)
    };
    if let Err(error) = result {
        warn!(file = %entry.path.display(), %error, "could not save text file");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not save text file",
        )
            .into_response();
    }

    if let Some(cached) = state.cache.write().await.get_mut(&id) {
        cached.item.size = bytes.len() as u64;
        cached.item.has_thumbnail = false;
        cached.thumbnail_jpeg = None;
        cached.contact_sheet_jpeg = None;
    }
    info!(file = %entry.path.display(), bytes = bytes.len(), encrypted = entry.encrypted, "text file saved");
    StatusCode::NO_CONTENT.into_response()
}

async fn transform_file(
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

fn bytes_response(bytes: Vec<u8>, mime: &str, disposition: Option<&str>) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff");
    if let Some(value) = disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, value);
    }
    builder.body(Body::from(bytes)).unwrap()
}

async fn thumbnail(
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
        .and_then(|entry| entry.thumbnail_jpeg.clone())
        .map(|bytes| bytes_response(bytes, "image/jpeg", None))
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}
async fn contact_sheet(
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
async fn content(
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
async fn download_one(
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
fn url_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn delete_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    delete_ids(&state, &headers, &[id]).await
}
async fn delete_many(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(ids): Json<Ids>,
) -> Response {
    delete_ids(&state, &headers, &ids.ids).await
}
async fn delete_ids(state: &AppState, headers: &HeaderMap, ids: &[String]) -> Response {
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

async fn move_many(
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

async fn download_many(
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

async fn frontend(uri: Uri) -> Response {
    let requested = uri.path().trim_start_matches('/');
    let path = if requested.is_empty() {
        "index.html"
    } else {
        requested
    };
    match Frontend::get(path).or_else(|| Frontend::get("index.html")) {
        Some(asset) => Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, mime_guess::from_path(path).first_or_octet_stream().as_ref()).header(header::CACHE_CONTROL, "no-store").header(header::CONTENT_SECURITY_POLICY, "default-src 'self'; img-src 'self' blob: data:; media-src 'self' blob:; style-src 'self'; script-src 'self'; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'").body(Body::from(asset.data)).unwrap(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown requested");
}

#[cfg(test)]
mod filename_tests {
    use super::*;

    #[test]
    fn hidden_names_are_short_deterministic_and_case_insensitive() {
        let folder = Path::new("vault");
        let first = storage_path(folder, "Example.PNG", true);
        let second = storage_path(folder, "example.png", true);
        assert_eq!(first, second);
        let outer = first.file_name().unwrap().to_string_lossy();
        assert_eq!(outer.len(), 28);
        assert!(outer.ends_with(".enc"));
        assert!(!outer.contains("example"));
    }

    #[test]
    fn folder_title_is_encrypted_replaceable_and_not_indexed() {
        let folder = std::env::temp_dir().join(format!(
            "privater-folder-metadata-test-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&folder).unwrap();
        let root = container::derive_master_key("passphrase", "vault-salt").unwrap();

        save_folder_title(&folder, &root, "Family archive").unwrap();
        assert_eq!(
            read_folder_title(&folder, &root).as_deref(),
            Some("Family archive")
        );
        assert!(candidates(&folder).is_empty());

        save_folder_title(&folder, &root, "Updated title").unwrap();
        assert_eq!(
            read_folder_title(&folder, &root).as_deref(),
            Some("Updated title")
        );

        std::fs::remove_dir_all(folder).unwrap();
    }
}
