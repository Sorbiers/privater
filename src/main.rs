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
mod state;
mod auth;
mod session;
mod vault;
mod folders;
mod files;
mod text;
mod playback;

pub(crate) use state::*;
pub(crate) use auth::*;
pub(crate) use session::*;
pub(crate) use vault::*;
pub(crate) use folders::*;
pub(crate) use files::*;
pub(crate) use text::*;
pub(crate) use playback::*;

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

#[derive(Embed)]
#[folder = "frontend/dist"]
struct Frontend;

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
    if let Some(reason) = privater::video::previews_unavailable_reason() {
        warn!(
            "video previews for ordinary files are disabled: {reason}. \
             Put ffmpeg.exe and ffprobe.exe next to privater.exe to enable them"
        );
    }
    let token: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let launch_code: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();
    let state = AppState {
        folder: Arc::new(folder.clone()),
        active_folder: Arc::new(RwLock::new(folder)),
        read_only: cli.read_only,
        hide_filenames: cli.hide_filenames,
        token: Arc::new(token.clone()),
        launch_code: Arc::new(std::sync::Mutex::new(Some(launch_code.clone()))),
        session_cookie: Arc::new(std::sync::OnceLock::new()),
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
        .route("/login", get(login))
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
    let _ = state
        .session_cookie
        .set(format!("privater_session_{}", bound.port()));
    let url = format!("http://{local_address}/login?code={launch_code}");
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
mod tests;
