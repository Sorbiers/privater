use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read, Seek, SeekFrom, Write},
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
use privater::container::{self, Metadata, VideoInfo};
use privater::video::{cached_video_previews, probe_video_info};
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

mod casting;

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
    /// Enable phone access and casting on the trusted local network.
    #[arg(long)]
    phone: bool,
    /// Four-digit one-time phone pairing code (requires --phone).
    #[arg(long, requires = "phone")]
    session_code: Option<String>,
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
    playback: Arc<RwLock<HashMap<String, (String, std::time::Instant)>>>,
    probes: Arc<RwLock<HashMap<String, (String, std::time::Instant)>>>,
    pairing: Arc<std::sync::Mutex<Pairing>>,
    cast: Arc<casting::CastState>,
}

struct Pairing {
    enabled: bool,
    code: String,
    expires: std::time::Instant,
    failures: u8,
    phone_token: Option<String>,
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
    cast_enabled: bool,
    can_unlock: bool,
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
    video: Option<VideoInfo>,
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
    anyhow::ensure!(
        !cli.phone || cli.address.is_loopback() || cli.address.is_unspecified(),
        "--phone requires the default address or 0.0.0.0 so the laptop can unlock over loopback"
    );
    let pair_code = cli
        .session_code
        .unwrap_or_else(|| format!("{:04}", rand::rng().random_range(0..10000)));
    anyhow::ensure!(
        pair_code.len() == 4 && pair_code.bytes().all(|c| c.is_ascii_digit()),
        "session code must be exactly four digits"
    );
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
        playback: Arc::new(RwLock::new(HashMap::new())),
        probes: Arc::new(RwLock::new(HashMap::new())),
        pairing: Arc::new(std::sync::Mutex::new(Pairing {
            enabled: cli.phone,
            code: pair_code.clone(),
            expires: std::time::Instant::now() + std::time::Duration::from_secs(600),
            failures: 0,
            phone_token: None,
        })),
        cast: Arc::new(casting::CastState::new(cli.phone)),
    };
    let app = Router::new()
        .route("/api/status", get(status))
        .route("/api/pair", post(pair_phone).layer(DefaultBodyLimit::max(1024)))
        .route("/api/cast/devices", get(casting::devices))
        .route("/api/cast/start", post(casting::start).layer(DefaultBodyLimit::max(6 * 1024 * 1024)))
        .route("/api/cast/control", post(casting::control))
        .route("/api/cast/status", get(casting::status))
        .route("/cast/media", get(casting::media).options(casting::preflight))
        .route("/cast/subtitles", get(casting::subtitles).options(casting::preflight))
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
        .route("/api/files/{id}/subtitles", get(video_subtitles))
        .route("/api/files/{id}/cast-probe", get(casting::inspect))
        .route(
            "/api/files/{id}/playback",
            post(start_playback)
                .delete(stop_playback)
                .get(playback_content),
        )
        .route(
            "/api/files/{id}/probe",
            post(start_probe).delete(stop_probe).get(probe_content),
        )
        .route("/api/files/{id}/download", get(download_one))
        .route("/api/files/{id}/text", get(text_get).put(text_put))
        .route("/api/files/{id}/transform", post(transform_file))
        .route("/api/files/{id}", delete(delete_one))
        .fallback(get(frontend))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<Body>| tracing::info_span!("http", method = %request.method(), path = %request.uri().path())))
        .with_state(state.clone());
    let bind_address = if cli.phone {
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
    } else {
        cli.address
    };
    let listener = TcpListener::bind((bind_address, cli.port))
        .await
        .context("failed to bind HTTP server")?;
    let bound = listener.local_addr()?;
    state
        .cast
        .port
        .store(bound.port(), std::sync::atomic::Ordering::Relaxed);
    let local_address = if bound.ip().is_unspecified() {
        std::net::SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), bound.port())
    } else {
        bound
    };
    let url = format!("http://{local_address}/?token={token}");
    info!(%bound, "Privater started");
    if !cli.no_open {
        if let Err(error) = webbrowser::open(&url) {
            warn!(%error, "could not open browser");
        }
    }
    println!("Privater: {url}");
    if cli.phone {
        println!("Phone pairing code: {pair_code} (valid for 10 minutes; unlock locally first)");
        let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
            .ok()
            .and_then(|socket| {
                socket.connect("192.0.2.1:80").ok()?;
                Some(socket.local_addr().ok()?.ip())
            });
        println!(
            "On your phone, open http://{}:{} (HTTP is visible on your trusted network).",
            lan_ip
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "<laptop-LAN-IP>".into()),
            bound.port()
        );
    }
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server failed")
}

fn authorized(headers: &HeaderMap, state: &AppState) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|v| {
            v == state.token.as_str()
                || state
                    .pairing
                    .lock()
                    .ok()
                    .and_then(|pairing| pairing.phone_token.clone())
                    .is_some_and(|token| token == v)
        })
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
}

async fn pair_phone(State(state): State<AppState>, Json(body): Json<PairRequest>) -> Response {
    let key = state.master_key.read().await;
    if key.is_none() {
        return (StatusCode::LOCKED, "Unlock the vault on the laptop first").into_response();
    }
    let Ok(mut pairing) = state.pairing.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !pairing.enabled
        || pairing.expires <= std::time::Instant::now()
        || pairing.phone_token.is_some()
        || pairing.failures >= 5
    {
        return (
            StatusCode::FORBIDDEN,
            "Pairing expired or unavailable; restart Privater",
        )
            .into_response();
    }
    if body.code != pairing.code {
        pairing.failures += 1;
        return (StatusCode::UNAUTHORIZED, "Incorrect pairing code").into_response();
    }
    let token: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    pairing.phone_token = Some(token.clone());
    pairing.code.clear();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"token":token})),
    )
        .into_response()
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
                    let thumbnail_jpeg = if privater::threemf::is_3mf(&filename) {
                        std::fs::File::open(path).ok().and_then(privater::threemf::thumbnail)
                    } else if mime.starts_with("image/") {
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
                                video: None,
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
                            video: metadata.video,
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
                            video: None,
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
        cast_enabled: state.cast.enabled(),
        can_unlock: headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|v| v == state.token.as_str()),
    })
    .into_response()
}

async fn unlock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UnlockRequest>,
) -> Response {
    if !headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|v| v == state.token.as_str())
    {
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
    state.cast.stop().await;
    if let Ok(mut pairing) = state.pairing.lock() {
        pairing.enabled = false;
    }
    state.playback.write().await.clear();
    state.probes.write().await.clear();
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
                video: None,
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

async fn video_subtitles(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let key = state.master_key.read().await;
    let Some(root) = key.as_ref() else {
        return StatusCode::LOCKED.into_response();
    };
    let subtitle = {
        let cache = state.cache.read().await;
        let Some(video) = cache.get(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !video.item.mime.starts_with("video/") || video.item.decryption_failed {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(stem) = Path::new(&video.item.filename)
            .file_stem()
            .and_then(|value| value.to_str())
        else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let wanted = format!("{stem}.vtt");
        let mut matches = cache.values().filter(|candidate| {
            candidate.path.parent() == video.path.parent()
                && !candidate.item.decryption_failed
                && candidate.item.filename.eq_ignore_ascii_case(&wanted)
        });
        let Some(subtitle) = matches.next() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if matches.next().is_some() {
            return (StatusCode::CONFLICT, "Multiple matching subtitle files").into_response();
        }
        if subtitle.item.size > MAX_TEXT_BYTES as u64 {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Subtitle file is too large").into_response();
        }
        subtitle.clone()
    };
    let result = (|| -> Result<Vec<u8>> {
        let mut file = std::fs::File::open(&subtitle.path)?;
        anyhow::ensure!(
            file.metadata()?.len() <= 16 * 1024 * 1024,
            "subtitle container is too large"
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if subtitle.encrypted {
            Ok(container::decrypt(root, &bytes)?.1)
        } else {
            Ok(bytes)
        }
    })();
    match result {
        Ok(bytes) if bytes.len() <= MAX_TEXT_BYTES && std::str::from_utf8(&bytes).is_ok() => {
            bytes_response(bytes, "text/vtt; charset=utf-8", None)
        }
        Ok(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Subtitle file is too large or not valid UTF-8",
        )
            .into_response(),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Subtitle file could not be read or decrypted",
        )
            .into_response(),
    }
}

fn probe_state(state: &AppState) -> AppState {
    let mut state = state.clone();
    state.playback = state.probes.clone();
    state
}

fn probe_cookie_path(response: &mut Response, id: &str) {
    if let Some(value) = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
    {
        let value = value.replace(
            &format!("/api/files/{id}/playback"),
            &format!("/api/files/{id}/probe"),
        );
        if let Ok(value) = value.parse() {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
    }
}

async fn start_probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mut response =
        start_playback(State(probe_state(&state)), headers, AxumPath(id.clone())).await;
    probe_cookie_path(&mut response, &id);
    response
}

async fn stop_probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mut response =
        stop_playback(State(probe_state(&state)), headers, AxumPath(id.clone())).await;
    probe_cookie_path(&mut response, &id);
    response
}

async fn probe_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    playback_content(State(probe_state(&state)), headers, AxumPath(id)).await
}

async fn start_playback(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    let key = state.master_key.read().await;
    if key.is_none() {
        return StatusCode::LOCKED.into_response();
    }
    let entry = state.cache.read().await.get(&id).cloned();
    if !entry
        .is_some_and(|entry| entry.item.mime.starts_with("video/") && !entry.item.decryption_failed)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let token: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let mut sessions = state.playback.write().await;
    sessions.retain(|_, (_, expires)| *expires > std::time::Instant::now());
    sessions.insert(
        id.clone(),
        (
            token.clone(),
            std::time::Instant::now() + std::time::Duration::from_secs(3600),
        ),
    );
    Response::builder().status(StatusCode::NO_CONTENT)
        .header(header::SET_COOKIE, format!("privater_playback={token}; HttpOnly; SameSite=Strict; Path=/api/files/{id}/playback; Max-Age=3600"))
        .header(header::CACHE_CONTROL, "no-store").body(Body::empty()).unwrap()
}

async fn stop_playback(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return unauthorized();
    }
    state.playback.write().await.remove(&id);
    Response::builder().status(StatusCode::NO_CONTENT).header(header::SET_COOKIE, format!("privater_playback=; HttpOnly; SameSite=Strict; Path=/api/files/{id}/playback; Max-Age=0")).header(header::CACHE_CONTROL, "no-store").body(Body::empty()).unwrap()
}

fn playback_range(value: Option<&str>, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let (start, end) = if let Some(value) = value {
        let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
        if last.contains(',') {
            return None;
        }
        if first.is_empty() {
            let suffix: u64 = last.parse().ok()?;
            if suffix == 0 {
                return None;
            }
            (size.saturating_sub(suffix), size - 1)
        } else {
            let start: u64 = first.parse().ok()?;
            let end = if last.is_empty() {
                size - 1
            } else {
                last.parse::<u64>().ok()?.min(size - 1)
            };
            (start, end)
        }
    } else {
        (0, size - 1)
    };
    if start >= size || end < start {
        return None;
    }
    Some((start, end.min(start.saturating_add(4 * 1024 * 1024 - 1))))
}

async fn playback_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let key = state.master_key.read().await;
    let Some(root) = key.as_ref() else {
        return StatusCode::LOCKED.into_response();
    };
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = cookie
        .split(';')
        .filter_map(|part| part.trim().strip_prefix("privater_playback="))
        .next()
        .unwrap_or("");
    let allowed = state
        .playback
        .read()
        .await
        .get(&id)
        .is_some_and(|(expected, expires)| {
            expected == token && *expires > std::time::Instant::now()
        });
    if !allowed {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(entry) = state.cache.read().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let size = entry.item.size;
    let requested = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let Some((start, end)) = playback_range(requested, size) else {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap();
    };
    let result = (|| -> Result<Vec<u8>> {
        let mut file = std::fs::File::open(&entry.path)?;
        if entry.encrypted {
            container::decrypt_range(root, &mut file, start, end)
        } else {
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = vec![0; (end - start + 1) as usize];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        }
    })();
    match result {
        Ok(bytes) => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, &entry.item.mime)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, bytes.len())
            .header(header::CACHE_CONTROL, "no-store, private")
            .header("X-Content-Type-Options", "nosniff")
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Video could not be read or authenticated",
        )
            .into_response(),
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

    #[tokio::test]
    async fn existing_encrypted_3mf_thumbnail_is_extracted_without_rewriting_file() {
        let folder = std::env::temp_dir().join(format!("privater-3mf-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&folder).unwrap();
        let root = Zeroizing::new([23u8; 32]);
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4).write_to(&mut png, ImageFormat::Png).unwrap();
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        archive.start_file("Metadata/thumbnail.png", SimpleFileOptions::default()).unwrap();
        archive.write_all(png.get_ref()).unwrap();
        let model = archive.finish().unwrap().into_inner();
        let metadata = Metadata { filename: "model.3mf".into(), mime: "application/octet-stream".into(), size: model.len() as u64, imported_ms: 0, thumbnail_jpeg: None, contact_sheet_jpeg: None, video: None };
        let original = container::encrypt(&root, &metadata, &model).unwrap();
        let path = folder.join("model.3mf.enc");
        std::fs::write(&path, &original).unwrap();
        let state = AppState {
            folder: Arc::new(folder.clone()), active_folder: Arc::new(RwLock::new(folder.clone())), read_only: false, hide_filenames: false,
            token: Arc::new("local".into()), salt: Arc::new(Zeroizing::new("salt".into())), master_key: Arc::new(RwLock::new(Some(root))),
            cache: Arc::new(RwLock::new(HashMap::new())), playback: Arc::new(RwLock::new(HashMap::new())), probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing { enabled: false, code: String::new(), expires: std::time::Instant::now(), failures: 0, phone_token: None })), cast: Arc::new(casting::CastState::new(false)),
        };
        let item = FileItem { id: "model".into(), filename: "model.3mf".into(), storage_filename: "model.3mf.enc".into(), mime: metadata.mime, size: model.len() as u64, imported_ms: 0, has_thumbnail: false, has_contact_sheet: false, decryption_failed: false, encrypted: true, video: None };
        state.cache.write().await.insert("model".into(), CachedEntry { path: path.clone(), item, thumbnail_jpeg: None, contact_sheet_jpeg: None, encrypted: true });
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer local".parse().unwrap());
        let result = thumbnail(State(state.clone()), headers, AxumPath("model".into())).await;
        assert_eq!(result.status(), StatusCode::OK);
        assert!(image::load_from_memory(&axum::body::to_bytes(result.into_body(), 1024 * 1024).await.unwrap()).is_ok());
        assert!(state.cache.read().await["model"].item.has_thumbnail);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn pdf_upload_keeps_thumbnail_inside_encrypted_container() {
        use axum::extract::FromRequest;
        let folder = std::env::temp_dir().join(format!("privater-pdf-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&folder).unwrap();
        let root = Zeroizing::new([19u8; 32]);
        let state = AppState {
            folder: Arc::new(folder.clone()), active_folder: Arc::new(RwLock::new(folder.clone())),
            read_only: false, hide_filenames: false, token: Arc::new("local".into()),
            salt: Arc::new(Zeroizing::new("salt".into())), master_key: Arc::new(RwLock::new(Some(root.clone()))),
            cache: Arc::new(RwLock::new(HashMap::new())), playback: Arc::new(RwLock::new(HashMap::new())),
            probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing { enabled: false, code: String::new(), expires: std::time::Instant::now(), failures: 0, phone_token: None })),
            cast: Arc::new(casting::CastState::new(false)),
        };
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2).write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg = jpeg.into_inner();
        let pdf = b"%PDF-1.4\nexample document\n%%EOF";
        let mut body = b"--test-boundary\r\nContent-Disposition: form-data; name=\"pdf_thumbnail\"; filename=\"sample.pdf\"\r\nContent-Type: image/jpeg\r\n\r\n".to_vec();
        body.extend_from_slice(&jpeg);
        body.extend_from_slice(b"\r\n--test-boundary\r\nContent-Disposition: form-data; name=\"files\"; filename=\"sample.pdf\"\r\nContent-Type: application/pdf\r\n\r\n");
        body.extend_from_slice(pdf);
        body.extend_from_slice(b"\r\n--test-boundary--\r\n");
        let request = axum::http::Request::builder().header(header::CONTENT_TYPE, "multipart/form-data; boundary=test-boundary").body(Body::from(body)).unwrap();
        let multipart = Multipart::from_request(request, &state).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer local".parse().unwrap());
        let response = upload(State(state.clone()), headers, Query(UploadQuery { conflict: None, destination: None, hide_filenames: None }), multipart).await;
        assert_eq!(response.status(), StatusCode::OK);
        let entry = state.cache.read().await.values().next().unwrap().clone();
        assert!(entry.item.has_thumbnail);
        let encrypted = std::fs::read(&entry.path).unwrap();
        let (metadata, plaintext) = container::decrypt(&root, &encrypted).unwrap();
        assert_eq!(metadata.thumbnail_jpeg.as_deref(), Some(jpeg.as_slice()));
        assert_eq!(plaintext, pdf);
        assert!(container::decrypt(&[20u8; 32], &encrypted).is_err());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn phone_pairing_is_one_time_and_cannot_unlock() {
        let folder = Arc::new(PathBuf::from("test-vault"));
        let state = AppState {
            folder: folder.clone(),
            active_folder: Arc::new(RwLock::new((*folder).clone())),
            read_only: false,
            hide_filenames: false,
            token: Arc::new("local-secret".into()),
            salt: Arc::new(Zeroizing::new("salt".into())),
            master_key: Arc::new(RwLock::new(None)),
            cache: Arc::new(RwLock::new(HashMap::new())),
            playback: Arc::new(RwLock::new(HashMap::new())),
            probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing {
                enabled: true,
                code: "0042".into(),
                expires: std::time::Instant::now() + std::time::Duration::from_secs(60),
                failures: 0,
                phone_token: None,
            })),
            cast: Arc::new(casting::CastState::new(false)),
        };
        assert_eq!(
            pair_phone(
                State(state.clone()),
                Json(PairRequest {
                    code: "0042".into()
                })
            )
            .await
            .status(),
            StatusCode::LOCKED
        );
        *state.master_key.write().await = Some(Zeroizing::new([7; 32]));
        assert_eq!(
            pair_phone(
                State(state.clone()),
                Json(PairRequest {
                    code: "9999".into()
                })
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        for _ in 0..4 {
            assert_eq!(
                pair_phone(
                    State(state.clone()),
                    Json(PairRequest {
                        code: "9999".into()
                    })
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            pair_phone(
                State(state.clone()),
                Json(PairRequest {
                    code: "0042".into()
                })
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        {
            let mut pairing = state.pairing.lock().unwrap();
            pairing.failures = 0;
            pairing.expires = std::time::Instant::now() - std::time::Duration::from_secs(1);
        }
        assert_eq!(
            pair_phone(
                State(state.clone()),
                Json(PairRequest {
                    code: "0042".into()
                })
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        state.pairing.lock().unwrap().expires =
            std::time::Instant::now() + std::time::Duration::from_secs(60);
        let result = pair_phone(
            State(state.clone()),
            Json(PairRequest {
                code: "0042".into(),
            }),
        )
        .await;
        assert_eq!(result.status(), StatusCode::OK);
        let body = axum::body::to_bytes(result.into_body(), 1024)
            .await
            .unwrap();
        let token = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(token.len() >= 32);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert!(authorized(&headers, &state));
        assert_eq!(
            pair_phone(
                State(state.clone()),
                Json(PairRequest {
                    code: "0042".into()
                })
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            unlock(
                State(state.clone()),
                headers.clone(),
                Json(UnlockRequest {
                    passphrase: "ignored".into()
                })
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            lock(State(state.clone()), headers.clone()).await.status(),
            StatusCode::NO_CONTENT
        );
        assert!(state.master_key.read().await.is_none());
        assert!(authorized(&headers, &state));
    }

    #[tokio::test]
    async fn playback_authentication_ranges_and_lock() {
        let folder =
            std::env::temp_dir().join(format!("privater-playback-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&folder).unwrap();
        let root = container::derive_master_key("test passphrase", "test salt").unwrap();
        let data = b"0123456789";
        let metadata = Metadata {
            filename: "video.mp4".into(),
            mime: "video/mp4".into(),
            size: data.len() as u64,
            imported_ms: 0,
            thumbnail_jpeg: None,
            contact_sheet_jpeg: None,
            video: None,
        };
        let plain = folder.join("plain.mp4");
        let encrypted = folder.join("video.enc");
        std::fs::write(&plain, data).unwrap();
        std::fs::write(
            &encrypted,
            container::encrypt(&root, &metadata, data).unwrap(),
        )
        .unwrap();
        let state = AppState {
            folder: Arc::new(folder.clone()),
            active_folder: Arc::new(RwLock::new(folder.clone())),
            read_only: false,
            hide_filenames: false,
            token: Arc::new("test-token".into()),
            salt: Arc::new(Zeroizing::new("test salt".into())),
            master_key: Arc::new(RwLock::new(Some(root))),
            cache: Arc::new(RwLock::new(HashMap::new())),
            playback: Arc::new(RwLock::new(HashMap::new())),
            probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing {
                enabled: false,
                code: String::new(),
                expires: std::time::Instant::now(),
                failures: 0,
                phone_token: None,
            })),
            cast: Arc::new(casting::CastState::new(false)),
        };
        let mut authorization = HeaderMap::new();
        authorization.insert(header::AUTHORIZATION, "Bearer test-token".parse().unwrap());
        for (id, path, encrypted) in [("plain", plain, false), ("encrypted", encrypted, true)] {
            let item = FileItem {
                id: id.into(),
                filename: "video.mp4".into(),
                storage_filename: "video.mp4".into(),
                mime: "video/mp4".into(),
                size: data.len() as u64,
                imported_ms: 0,
                has_thumbnail: false,
                has_contact_sheet: false,
                decryption_failed: false,
                encrypted,
                video: None,
            };
            state.cache.write().await.insert(
                id.into(),
                CachedEntry {
                    path,
                    item,
                    thumbnail_jpeg: None,
                    contact_sheet_jpeg: None,
                    encrypted,
                },
            );
            let mut inspect_headers = authorization.clone();
            inspect_headers.insert(header::RANGE, "bytes=3-6".parse().unwrap());
            let inspected =
                casting::inspect(State(state.clone()), inspect_headers, AxumPath(id.into())).await;
            assert_eq!(inspected.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(
                axum::body::to_bytes(inspected.into_body(), 1024)
                    .await
                    .unwrap()
                    .as_ref(),
                b"3456"
            );
            assert_eq!(
                casting::inspect(State(state.clone()), HeaderMap::new(), AxumPath(id.into()))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                video_subtitles(
                    State(state.clone()),
                    authorization.clone(),
                    AxumPath(id.into())
                )
                .await
                .status(),
                StatusCode::NOT_FOUND
            );
            let subtitle_bytes = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n";
            let subtitle_path = folder.join(if encrypted {
                "subtitle.enc"
            } else {
                "video.vtt"
            });
            let subtitle_metadata = Metadata {
                filename: "video.vtt".into(),
                mime: "text/vtt".into(),
                size: subtitle_bytes.len() as u64,
                imported_ms: 0,
                thumbnail_jpeg: None,
                contact_sheet_jpeg: None,
                video: None,
            };
            let stored = if encrypted {
                container::encrypt(
                    state.master_key.read().await.as_ref().unwrap(),
                    &subtitle_metadata,
                    subtitle_bytes,
                )
                .unwrap()
            } else {
                subtitle_bytes.to_vec()
            };
            std::fs::write(&subtitle_path, stored).unwrap();
            let subtitle_item = FileItem {
                id: "subtitle".into(),
                filename: "video.vtt".into(),
                storage_filename: "subtitle".into(),
                mime: "text/vtt".into(),
                size: subtitle_bytes.len() as u64,
                imported_ms: 0,
                has_thumbnail: false,
                has_contact_sheet: false,
                decryption_failed: false,
                encrypted,
                video: None,
            };
            state.cache.write().await.insert(
                "subtitle".into(),
                CachedEntry {
                    path: subtitle_path,
                    item: subtitle_item,
                    thumbnail_jpeg: None,
                    contact_sheet_jpeg: None,
                    encrypted,
                },
            );
            assert_eq!(
                video_subtitles(State(state.clone()), HeaderMap::new(), AxumPath(id.into()))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let subtitle = video_subtitles(
                State(state.clone()),
                authorization.clone(),
                AxumPath(id.into()),
            )
            .await;
            assert_eq!(subtitle.status(), StatusCode::OK);
            assert_eq!(
                subtitle.headers()[header::CONTENT_TYPE],
                "text/vtt; charset=utf-8"
            );
            assert_eq!(
                axum::body::to_bytes(subtitle.into_body(), 1024)
                    .await
                    .unwrap()
                    .as_ref(),
                subtitle_bytes
            );
            state.cache.write().await.remove("subtitle");
            assert_eq!(
                playback_content(State(state.clone()), HeaderMap::new(), AxumPath(id.into()))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let started = start_playback(
                State(state.clone()),
                authorization.clone(),
                AxumPath(id.into()),
            )
            .await;
            let cookie = started.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned();
            let mut request = HeaderMap::new();
            request.insert(header::COOKIE, cookie.parse().unwrap());
            request.insert(header::RANGE, "bytes=3-6".parse().unwrap());
            let probe = start_probe(
                State(state.clone()),
                authorization.clone(),
                AxumPath(id.into()),
            )
            .await;
            let probe_cookie = probe.headers()[header::SET_COOKIE].to_str().unwrap();
            assert!(probe_cookie.contains(&format!("Path=/api/files/{id}/probe")));
            let mut probe_request = HeaderMap::new();
            probe_request.insert(
                header::COOKIE,
                probe_cookie.split(';').next().unwrap().parse().unwrap(),
            );
            probe_request.insert(header::RANGE, "bytes=3-6".parse().unwrap());
            assert_eq!(
                probe_content(
                    State(state.clone()),
                    probe_request.clone(),
                    AxumPath(id.into())
                )
                .await
                .status(),
                StatusCode::PARTIAL_CONTENT
            );
            stop_probe(
                State(state.clone()),
                authorization.clone(),
                AxumPath(id.into()),
            )
            .await;
            assert_eq!(
                probe_content(State(state.clone()), probe_request, AxumPath(id.into()))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            let response =
                playback_content(State(state.clone()), request.clone(), AxumPath(id.into())).await;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 3-6/10");
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 100)
                    .await
                    .unwrap()
                    .as_ref(),
                b"3456"
            );
            stop_playback(
                State(state.clone()),
                authorization.clone(),
                AxumPath(id.into()),
            )
            .await;
            assert_eq!(
                playback_content(State(state.clone()), request, AxumPath(id.into()))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let issued = start_playback(
            State(state.clone()),
            authorization.clone(),
            AxumPath("plain".into()),
        )
        .await;
        let issued_cookie = issued.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        lock(State(state.clone()), authorization.clone()).await;
        let restored_key = container::derive_master_key("test passphrase", "test salt").unwrap();
        *state.master_key.write().await = Some(restored_key);
        let mut stale_request = HeaderMap::new();
        stale_request.insert(header::COOKIE, issued_cookie.parse().unwrap());
        assert_eq!(
            playback_content(
                State(state.clone()),
                stale_request,
                AxumPath("plain".into())
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        lock(State(state.clone()), authorization.clone()).await;
        assert_eq!(
            start_playback(
                State(state.clone()),
                authorization,
                AxumPath("plain".into())
            )
            .await
            .status(),
            StatusCode::LOCKED
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn playback_ranges_handle_seeks_suffixes_and_invalid_inputs() {
        assert_eq!(playback_range(Some("bytes=10-19"), 100), Some((10, 19)));
        assert_eq!(playback_range(Some("bytes=95-"), 100), Some((95, 99)));
        assert_eq!(playback_range(Some("bytes=-5"), 100), Some((95, 99)));
        assert_eq!(playback_range(Some("bytes=100-"), 100), None);
        assert_eq!(playback_range(Some("bytes=5-4"), 100), None);
        assert_eq!(playback_range(Some("bytes=0-1,4-5"), 100), None);
        assert_eq!(playback_range(None, 0), None);
        assert_eq!(
            playback_range(Some("bytes=0-"), 10_000_000),
            Some((0, 4 * 1024 * 1024 - 1))
        );
    }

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
