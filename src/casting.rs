use crate::{authorized, container, playback_range, video_subtitles, AppState, CachedEntry};
use axum::{
    body::Body,
    extract::{ConnectInfo, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::stream;
use oxicast::{CastApp, CastClient, MediaInfo};
use rand::{distr::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};

const TTL: Duration = Duration::from_secs(4 * 60 * 60);
const CHUNK: u64 = 4 * 1024 * 1024;

pub struct CastState {
    enabled: bool,
    /// Port of the main server.
    pub port: AtomicU16,
    /// Address the main server is bound to; set once at startup.
    main_ip: std::sync::OnceLock<IpAddr>,
    /// Port the Chromecast fetches media from in the current session.
    media_port: AtomicU16,
    /// Cast-only listener on the LAN, opened when the main server is loopback-only.
    media_listener: Mutex<Option<MediaListener>>,
    devices: RwLock<HashMap<String, oxicast::DeviceInfo>>,
    session: Mutex<Option<Session>>,
    transition: Mutex<()>,
}

struct MediaListener {
    host: IpAddr,
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

struct Session {
    receiver: IpAddr,
    ticket: String,
    expires: Instant,
    files: HashMap<String, CachedEntry>,
    subtitles: HashMap<String, (Vec<u8>, String)>,
    client: Option<CastClient>,
    slideshow: Option<tokio::task::JoinHandle<()>>,
    paused: Arc<AtomicBool>,
    order: Vec<String>,
    index: usize,
    host: IpAddr,
    transport: String,
    app_session: String,
    interval: Option<Duration>,
    started: Instant,
    rate: f64,
    media_session_id: i64,
}

impl CastState {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            port: AtomicU16::new(0),
            main_ip: std::sync::OnceLock::new(),
            media_port: AtomicU16::new(0),
            media_listener: Mutex::new(None),
            devices: RwLock::new(HashMap::new()),
            session: Mutex::new(None),
            transition: Mutex::new(()),
        }
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    /// Records where the main server listens, so casting knows whether a
    /// Chromecast can reach it directly.
    pub fn set_main_address(&self, address: SocketAddr) {
        self.port.store(address.port(), Ordering::Relaxed);
        let _ = self.main_ip.set(address.ip());
    }
    pub async fn stop(&self) {
        let session = self.session.lock().await.take();
        if let Some(session) = session {
            if let Some(task) = session.slideshow {
                task.abort();
            }
            if let Some(client) = session.client {
                let _ = tokio::time::timeout(Duration::from_secs(3), client.disconnect()).await;
            }
        }
        if let Some(listener) = self.media_listener.lock().await.take() {
            listener.task.abort();
            tracing::info!(host = %listener.host, port = listener.port, "cast media listener closed");
        }
    }
}

/// Whether a Chromecast can fetch media from a server bound to `main_ip`
/// when the laptop's LAN address is `host`.
fn main_server_reachable(main_ip: Option<IpAddr>, host: IpAddr) -> bool {
    main_ip.is_some_and(|ip| ip.is_unspecified() || ip == host)
}

/// Returns the port the Chromecast should fetch media from. When the main
/// server only listens on loopback, opens a separate listener on the LAN
/// address that serves nothing but ticketed cast media and subtitles.
async fn media_port(state: &AppState, host: IpAddr) -> std::io::Result<u16> {
    if main_server_reachable(state.cast.main_ip.get().copied(), host) {
        return Ok(state.cast.port.load(Ordering::Relaxed));
    }
    let mut slot = state.cast.media_listener.lock().await;
    if let Some(listener) = slot.as_ref() {
        if listener.host == host && !listener.task.is_finished() {
            return Ok(listener.port);
        }
    }
    if let Some(old) = slot.take() {
        old.task.abort();
    }
    let listener = tokio::net::TcpListener::bind((host, 0)).await?;
    let port = listener.local_addr()?.port();
    let app = axum::Router::new()
        .route("/cast/media", axum::routing::get(media).options(preflight))
        .route("/cast/subtitles", axum::routing::get(subtitles).options(preflight))
        .with_state(state.clone());
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            tracing::warn!(%error, "cast media listener failed");
        }
    });
    tracing::info!(%host, port, "cast media listener opened");
    *slot = Some(MediaListener { host, port, task });
    Ok(port)
}

#[derive(Serialize)]
struct Device {
    id: String,
    name: String,
    model: Option<String>,
}

pub async fn devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !state.cast.enabled {
        return (
            StatusCode::FORBIDDEN,
            "Casting is disabled",
        )
            .into_response();
    }
    if state.master_key.read().await.is_none() {
        return StatusCode::LOCKED.into_response();
    }
    match oxicast::discovery::discover_devices(Duration::from_secs(3)).await {
        Ok(devices) => {
            let mut store = state.cast.devices.write().await;
            store.clear();
            let list: Vec<Device> = devices
                .into_iter()
                .map(|device| {
                    let id = format!("{}:{}", device.ip, device.port);
                    let result = Device {
                        id: id.clone(),
                        name: device.name.clone(),
                        model: device.model.clone(),
                    };
                    store.insert(id, device);
                    result
                })
                .collect();
            Json(list).into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not discover Cast devices",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct StartRequest {
    device: String,
    ids: Vec<String>,
    interval_seconds: Option<u64>,
    subtitle: Option<String>,
    subtitle_language: Option<String>,
    #[serde(default)]
    subtitles: HashMap<String, SubtitleInput>,
    #[serde(default)]
    disable_subtitles: bool,
}

#[derive(Deserialize)]
pub struct SubtitleInput {
    text: String,
    language: Option<String>,
}

fn route_ip(target: SocketAddr) -> std::io::Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(target)?;
    Ok(socket.local_addr()?.ip())
}

fn is_lan_device(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(value) if value.is_private() || value.is_link_local())
}

fn media_url(host: IpAddr, port: u16, ticket: &str, id: &str) -> String {
    format!("http://{host}:{port}/cast/media?ticket={ticket}&id={id}")
}

async fn load(
    client: &CastClient,
    transport: &str,
    session_id: &str,
    url: &str,
    mime: &str,
    subtitle: Option<&str>,
    language: &str,
) -> Result<i64, String> {
    if let Some(subtitle_url) = subtitle {
        let response = client
            .send_raw(
                "urn:x-cast:com.google.cast.media",
                transport,
                subtitle_load_payload(session_id, url, mime, subtitle_url, language),
            )
            .await
            .map_err(|error| error.to_string())?;
        if response.get("type").and_then(|v| v.as_str()) != Some("MEDIA_STATUS")
            || !response
                .get("status")
                .and_then(|v| v.as_array())
                .and_then(|v| v.first())
                .and_then(|v| v.get("mediaSessionId"))
                .and_then(|v| v.as_i64())
                .is_some_and(|id| id > 0)
        {
            return Err("Chromecast rejected the media or subtitle track".into());
        }
        Ok(response["status"][0]["mediaSessionId"].as_i64().unwrap())
    } else {
        client
            .load_media(&MediaInfo::new(url, mime), true, 0.0, None)
            .await
            .map(|status| status.media_session_id as i64)
            .map_err(|error| error.to_string())
    }
}

fn subtitle_load_payload(
    session_id: &str,
    url: &str,
    mime: &str,
    subtitle_url: &str,
    language: &str,
) -> serde_json::Value {
    serde_json::json!({
        "type":"LOAD", "sessionId":session_id, "autoplay":true, "currentTime":0,
        "media":{"contentId":url,"contentType":mime,"streamType":"BUFFERED","tracks":[{"trackId":1,"type":"TEXT","trackContentId":subtitle_url,"trackContentType":"text/vtt","subtype":"SUBTITLES","name":"Subtitles","language":language}]},
        "activeTrackIds":[1]
    })
}

pub async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<StartRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !state.cast.enabled {
        return (StatusCode::FORBIDDEN, "Casting is disabled").into_response();
    }
    if body.ids.is_empty() || body.ids.len() > 500 {
        return (StatusCode::BAD_REQUEST, "Select between 1 and 500 files").into_response();
    }
    let device = state.cast.devices.read().await.get(&body.device).cloned();
    let address = if let Some(device) = device {
        SocketAddr::new(device.ip, device.port)
    } else if let Some(ip) = body
        .device
        .strip_prefix("manual:")
        .and_then(|value| value.parse::<std::net::Ipv4Addr>().ok())
    {
        SocketAddr::new(IpAddr::V4(ip), 8009)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            "Select a discovered device or enter its local IP address",
        )
            .into_response();
    };
    if !is_lan_device(address.ip()) {
        return (StatusCode::BAD_REQUEST, "Invalid Cast device").into_response();
    }
    let host = match route_ip(address) {
        Ok(ip) if !ip.is_loopback() => ip,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "Could not determine the laptop's LAN address",
            )
                .into_response()
        }
    };
    if state.master_key.read().await.is_none() {
        return StatusCode::LOCKED.into_response();
    }
    let entries: Vec<CachedEntry> = {
        let cache = state.cache.read().await;
        let mut entries = Vec::new();
        for id in &body.ids {
            let Some(entry) = cache.get(id) else {
                return (StatusCode::NOT_FOUND, "File not found").into_response();
            };
            if entry.item.decryption_failed
                || !(entry.item.mime.starts_with("image/")
                    || entry.item.mime.starts_with("audio/")
                    || entry.item.mime.starts_with("video/"))
            {
                return (StatusCode::BAD_REQUEST, "Unsupported or unreadable file").into_response();
            }
            entries.push(entry.clone());
        }
        entries
    };
    if body.subtitle.as_ref().is_some_and(|value| {
        value.len() > 5 * 1024 * 1024 || !value.trim_start_matches('\u{feff}').starts_with("WEBVTT")
    }) {
        return (StatusCode::BAD_REQUEST, "Invalid WebVTT subtitles").into_response();
    }
    if body.subtitles.iter().any(|(id, value)| {
        !body.ids.contains(id)
            || value.text.len() > 5 * 1024 * 1024
            || !value
                .text
                .trim_start_matches('\u{feff}')
                .starts_with("WEBVTT")
    }) {
        return (StatusCode::BAD_REQUEST, "Invalid queue subtitles").into_response();
    }
    let mut subtitles = HashMap::new();
    if !body.disable_subtitles {
        for entry in entries
            .iter()
            .filter(|entry| entry.item.mime.starts_with("video/"))
        {
            let id = &entry.item.id;
            let supplied = body
                .subtitles
                .get(id)
                .map(|value| {
                    (
                        value.text.clone().into_bytes(),
                        value.language.clone().unwrap_or_else(|| "und".into()),
                    )
                })
                .or_else(|| {
                    if id == &body.ids[0] {
                        body.subtitle.as_ref().map(|value| {
                            (
                                value.as_bytes().to_vec(),
                                body.subtitle_language
                                    .clone()
                                    .unwrap_or_else(|| "und".into()),
                            )
                        })
                    } else {
                        None
                    }
                });
            if let Some(value) = supplied {
                subtitles.insert(id.clone(), value);
                continue;
            }
            let response = video_subtitles(
                State(state.clone()),
                headers.clone(),
                axum::extract::Path(id.clone()),
            )
            .await;
            if response.status() == StatusCode::OK {
                if let Ok(bytes) = axum::body::to_bytes(response.into_body(), 5 * 1024 * 1024).await
                {
                    subtitles.insert(id.clone(), (bytes.to_vec(), "und".into()));
                }
            }
        }
    }
    let key = state.master_key.read().await;
    if key.is_none() {
        return StatusCode::LOCKED.into_response();
    }
    state.cast.stop().await;
    let port = match media_port(&state, host).await {
        Ok(port) => port,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not open a local network port for the Chromecast",
            )
                .into_response()
        }
    };
    state.cast.media_port.store(port, Ordering::Relaxed);
    let client = match tokio::time::timeout(
        Duration::from_secs(8),
        CastClient::connect(&address.ip().to_string(), address.port()),
    )
    .await
    {
        Ok(Ok(client)) => client,
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Could not connect to the Chromecast",
            )
                .into_response()
        }
    };
    let application = match tokio::time::timeout(
        Duration::from_secs(10),
        client.launch_app(&CastApp::DefaultMediaReceiver),
    )
    .await
    {
        Ok(Ok(application)) => application,
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                "Could not launch the Cast receiver",
            )
                .into_response()
        }
    };
    let ticket: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let first = &entries[0];
    let url = media_url(host, port, &ticket, &first.item.id);
    let subtitle_url = subtitles.get(&first.item.id).map(|_| {
        format!(
            "http://{host}:{port}/cast/subtitles?ticket={ticket}&id={}",
            first.item.id
        )
    });
    let subtitle_language = subtitles
        .get(&first.item.id)
        .map(|value| value.1.clone())
        .unwrap_or_else(|| "und".into());
    let paused = Arc::new(AtomicBool::new(false));
    let mut session = state.cast.session.lock().await;
    *session = Some(Session {
        receiver: address.ip(),
        ticket: ticket.clone(),
        expires: Instant::now() + TTL,
        files: entries
            .iter()
            .map(|entry| (entry.item.id.clone(), entry.clone()))
            .collect(),
        subtitles,
        client: Some(client.clone()),
        slideshow: None,
        paused: paused.clone(),
        order: body.ids.clone(),
        index: 0,
        host,
        transport: application.transport_id.clone(),
        app_session: application.session_id.clone(),
        interval: match body.interval_seconds.unwrap_or(8) {
            0 => None,
            seconds => Some(Duration::from_secs(seconds.clamp(2, 3600))),
        },
        started: Instant::now(),
        rate: 1.0,
        media_session_id: 0,
    });
    drop(session);
    match tokio::time::timeout(
        Duration::from_secs(15),
        load(
            &client,
            &application.transport_id,
            &application.session_id,
            &url,
            &first.item.mime,
            subtitle_url.as_deref(),
            Some(subtitle_language.as_str())
                .filter(|value| {
                    value.len() <= 16
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                .unwrap_or("und"),
        ),
    )
    .await
    {
        Ok(Ok(id)) => {
            if let Some(session) = state
                .cast
                .session
                .lock()
                .await
                .as_mut()
                .filter(|s| s.ticket == ticket)
            {
                session.media_session_id = id;
                session.started = Instant::now();
            }
        }
        _ => {
            state.cast.stop().await;
            return (
                StatusCode::BAD_GATEWAY,
                "Chromecast could not load the media; check the network and supported format",
            )
                .into_response();
        }
    }
    if entries.len() > 1 {
        let weak = Arc::downgrade(&state.cast);
        let queue_ticket = ticket.clone();
        let slideshow = tokio::spawn(async move {
            queue_worker(weak, queue_ticket).await;
        });
        if let Some(session) = state.cast.session.lock().await.as_mut() {
            if session.ticket == ticket {
                session.slideshow = Some(slideshow);
            } else {
                slideshow.abort();
            }
        } else {
            slideshow.abort();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

fn queue_target(index: usize, len: usize, direction: i32) -> Option<usize> {
    if len == 0 || index >= len || direction == 0 {
        return None;
    }
    let step = if direction.abs() == 2 {
        len.div_ceil(10)
    } else {
        1
    };
    let target = if direction < 0 {
        index.saturating_sub(step)
    } else {
        index.saturating_add(step).min(len - 1)
    };
    (target != index).then_some(target)
}

fn image_due(elapsed: Duration, interval: Option<Duration>) -> bool {
    interval.is_some_and(|interval| elapsed >= interval)
}

async fn switch_item(
    cast: &CastState,
    ticket: &str,
    expected: Option<usize>,
    direction: i32,
) -> Result<(), String> {
    let _transition = cast.transition.lock().await;
    let (client, target, index, host, transport, app_session, subtitle, language) = {
        let guard = cast.session.lock().await;
        let session = guard
            .as_ref()
            .filter(|session| session.ticket == ticket)
            .ok_or("Cast session ended")?;
        if expected.is_some_and(|value| value != session.index) {
            return Ok(());
        }
        let index = queue_target(session.index, session.order.len(), direction)
            .ok_or("No more items in that direction")?;
        let entry = session
            .files
            .get(&session.order[index])
            .ok_or("Queue item no longer exists")?
            .clone();
        let data = session.subtitles.get(&entry.item.id);
        (
            session.client.clone().ok_or("Chromecast disconnected")?,
            entry,
            index,
            session.host,
            session.transport.clone(),
            session.app_session.clone(),
            data.is_some(),
            data.map(|value| value.1.clone())
                .unwrap_or_else(|| "und".into()),
        )
    };
    let port = cast.media_port.load(Ordering::Relaxed);
    let url = media_url(host, port, ticket, &target.item.id);
    let subtitle_url = subtitle.then(|| {
        format!(
            "http://{host}:{port}/cast/subtitles?ticket={ticket}&id={}",
            target.item.id
        )
    });
    let language = if language.len() <= 16
        && language
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'-')
    {
        language.as_str()
    } else {
        "und"
    };
    let media_id = tokio::time::timeout(
        Duration::from_secs(15),
        load(
            &client,
            &transport,
            &app_session,
            &url,
            &target.item.mime,
            subtitle_url.as_deref(),
            language,
        ),
    )
    .await
    .map_err(|_| "Chromecast timed out".to_owned())??;
    let mut guard = cast.session.lock().await;
    if let Some(session) = guard.as_mut().filter(|session| session.ticket == ticket) {
        session.index = index;
        session.media_session_id = media_id;
        session.started = Instant::now();
        session.rate = 1.0;
        session.paused.store(false, Ordering::Relaxed);
    }
    Ok(())
}

async fn queue_worker(weak: std::sync::Weak<CastState>, ticket: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Some(cast) = weak.upgrade() else {
            return;
        };
        let snapshot = {
            let guard = cast.session.lock().await;
            let Some(session) = guard.as_ref().filter(|session| session.ticket == ticket) else {
                return;
            };
            if session.paused.load(Ordering::Relaxed) {
                continue;
            }
            let Some(item) = session.files.get(&session.order[session.index]) else {
                return;
            };
            (
                session.index,
                item.item.mime.clone(),
                session.started,
                session.interval,
                session.client.clone(),
                session.media_session_id,
            )
        };
        let advance = if snapshot.1.starts_with("image/") {
            image_due(snapshot.2.elapsed(), snapshot.3)
        } else if snapshot.2.elapsed() < Duration::from_secs(2) {
            false
        } else if let Some(client) = snapshot.4 {
            matches!(tokio::time::timeout(Duration::from_secs(3), client.media_status()).await, Ok(Ok(Some(status))) if status.idle_reason == Some(oxicast::IdleReason::Finished) && status.media_session_id as i64 == snapshot.5)
        } else {
            false
        };
        if advance {
            let _ = switch_item(&cast, &ticket, Some(snapshot.0), 1).await;
        }
    }
}

#[derive(Deserialize)]
pub struct ControlRequest {
    action: String,
    position: Option<f64>,
    rate: Option<f64>,
}

pub async fn control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ControlRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body.action == "stop" {
        state.cast.stop().await;
        return StatusCode::NO_CONTENT.into_response();
    }
    let (ticket, client, transport, image, index, media_id) = {
        let guard = state.cast.session.lock().await;
        let Some(session) = guard.as_ref() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Some(client) = session.client.clone() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        (
            session.ticket.clone(),
            client,
            session.transport.clone(),
            session.files[&session.order[session.index]]
                .item
                .mime
                .starts_with("image/"),
            session.index,
            session.media_session_id,
        )
    };
    if matches!(
        body.action.as_str(),
        "prev" | "next" | "page_up" | "page_down"
    ) {
        return match switch_item(
            &state.cast,
            &ticket,
            Some(index),
            match body.action.as_str() {
                "prev" => -1,
                "page_up" => -2,
                "page_down" => 2,
                _ => 1,
            },
        )
        .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => (StatusCode::BAD_GATEWAY, error).into_response(),
        };
    }
    let result: Result<(), String> = match body.action.as_str() {
        "pause" | "play" if image => Ok(()),
        "pause" => client.pause().await.map(|_| ()).map_err(|e| e.to_string()),
        "play" => client.play().await.map(|_| ()).map_err(|e| e.to_string()),
        "seek" if !image && body.position.is_some_and(|p| p.is_finite() && p >= 0.0) => client.seek(body.position.unwrap()).await.map(|_| ()).map_err(|e| e.to_string()),
        "speed" if !image && body.rate.is_some_and(|r| r.is_finite() && (0.5..=2.0).contains(&r)) => {
            match client.send_raw("urn:x-cast:com.google.cast.media", &transport, serde_json::json!({"type":"SET_PLAYBACK_RATE", "mediaSessionId":media_id, "playbackRate":body.rate.unwrap()})).await {
                Ok(value) if value.get("type").and_then(|v| v.as_str()) == Some("MEDIA_STATUS") => Ok(()),
                _ => Err("Playback speed is not supported by this receiver".into())
            }
        },
        _ => return (StatusCode::BAD_REQUEST, "Invalid Cast action").into_response(),
    };
    match result {
        Ok(()) => {
            let mut guard = state.cast.session.lock().await;
            if let Some(session) = guard
                .as_mut()
                .filter(|s| s.ticket == ticket && s.index == index)
            {
                if body.action == "pause" {
                    session.paused.store(true, Ordering::Relaxed);
                }
                if body.action == "play" {
                    session.paused.store(false, Ordering::Relaxed);
                    if image {
                        session.started = Instant::now();
                    }
                }
                if body.action == "speed" {
                    session.rate = body.rate.unwrap();
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => (StatusCode::BAD_GATEWAY, error).into_response(),
    }
}

pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let snapshot = {
        let guard = state.cast.session.lock().await;
        let Some(session) = guard.as_ref() else {
            return Json(serde_json::json!({"active":false})).into_response();
        };
        let item = &session.files[&session.order[session.index]].item;
        (
            session.client.clone(),
            session.index,
            session.order.len(),
            item.filename.clone(),
            item.mime.clone(),
            session.paused.load(Ordering::Relaxed),
            session.rate,
            session.media_session_id,
            session
                .order
                .iter()
                .filter(|id| session.files[*id].item.mime.starts_with("image/"))
                .count(),
            session
                .order
                .iter()
                .take(session.index + 1)
                .filter(|id| session.files[*id].item.mime.starts_with("image/"))
                .count(),
        )
    };
    let media = if !snapshot.4.starts_with("image/") {
        if let Some(client) = snapshot.0 {
            tokio::time::timeout(Duration::from_secs(3), client.media_status())
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .filter(|s| s.media_session_id as i64 == snapshot.7)
        } else {
            None
        }
    } else {
        None
    };
    Json(serde_json::json!({"active":true,"index":snapshot.1,"count":snapshot.2,"filename":snapshot.3,"mime":snapshot.4,"paused":snapshot.5,"rate":snapshot.6,"imageCount":snapshot.8,"imageNumber":snapshot.9,"currentTime":media.as_ref().map(|m|m.current_time),"duration":media.and_then(|m|m.duration)})).into_response()
}

#[derive(Deserialize, Clone)]
pub struct Access {
    ticket: String,
    id: Option<String>,
}

async fn entry(state: &AppState, peer: IpAddr, access: &Access) -> Option<CachedEntry> {
    let sessions = state.cast.session.lock().await;
    let session = sessions.as_ref()?;
    if !access_allowed(
        session.receiver,
        &session.ticket,
        session.expires,
        peer,
        &access.ticket,
    ) {
        return None;
    }
    session.files.get(access.id.as_deref()?).cloned()
}

fn access_allowed(
    receiver: IpAddr,
    expected: &str,
    expires: Instant,
    peer: IpAddr,
    ticket: &str,
) -> bool {
    receiver == peer && expected == ticket && expires > Instant::now()
}

pub async fn media(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(access): Query<Access>,
    headers: HeaderMap,
) -> Response {
    let Some(file) = entry(&state, peer.ip(), &access).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if file.item.size == 0 {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let has_range = headers.contains_key(header::RANGE);
    let (start, end) = if has_range {
        match playback_range(
            headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
            file.item.size,
        ) {
            Some(range) => range,
            None => return StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
        }
    } else {
        (0, file.item.size - 1)
    };
    let mime = file.item.mime.clone();
    let total = file.item.size;
    let output = stream::try_unfold(
        (state, peer.ip(), access, start),
        move |(state, peer, access, position)| async move {
            if position > end {
                return Ok::<_, std::io::Error>(None);
            }
            let file = entry(&state, peer, &access)
                .await
                .ok_or_else(|| std::io::Error::other("Cast access revoked"))?;
            let key = state.master_key.read().await;
            let root = key
                .as_ref()
                .ok_or_else(|| std::io::Error::other("Vault locked"))?;
            let last = end.min(position.saturating_add(CHUNK - 1));
            let bytes = (|| -> anyhow::Result<Vec<u8>> {
                use std::io::{Read, Seek, SeekFrom};
                let mut input = std::fs::File::open(&file.path)?;
                if file.encrypted {
                    container::decrypt_range(root, &mut input, position, last)
                } else {
                    input.seek(SeekFrom::Start(position))?;
                    let mut bytes = vec![0; (last - position + 1) as usize];
                    input.read_exact(&mut bytes)?;
                    Ok(bytes)
                }
            })()
            .map_err(|_| std::io::Error::other("Could not authenticate media"))?;
            drop(key);
            Ok(Some((bytes, (state, peer, access, last + 1))))
        },
    );
    let mut response = Response::builder()
        .status(if has_range {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, end - start + 1)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store, private")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Length, Content-Range, Accept-Ranges",
        )
        .header("X-Content-Type-Options", "nosniff");
    if has_range {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    response.body(Body::from_stream(output)).unwrap()
}

pub async fn subtitles(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(access): Query<Access>,
) -> Response {
    let key = state.master_key.read().await;
    if key.is_none() {
        return StatusCode::LOCKED.into_response();
    }
    let session = state.cast.session.lock().await;
    let Some(session) = session.as_ref() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !access_allowed(
        session.receiver,
        &session.ticket,
        session.expires,
        peer.ip(),
        &access.ticket,
    ) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((bytes, _)) = access
        .id
        .as_ref()
        .and_then(|id| session.subtitles.get(id))
        .cloned()
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store, private")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(bytes))
        .unwrap()
}

pub async fn preflight() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap()
}

pub async fn inspect(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let key = state.master_key.read().await;
    let Some(root) = key.as_ref() else {
        return StatusCode::LOCKED.into_response();
    };
    let Some(file) = state.cache.read().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !file.item.mime.starts_with("video/") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some((start, end)) = playback_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        file.item.size,
    ) else {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    };
    let bytes = (|| -> anyhow::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut input = std::fs::File::open(&file.path)?;
        if file.encrypted {
            container::decrypt_range(root, &mut input, start, end)
        } else {
            input.seek(SeekFrom::Start(start))?;
            let mut bytes = vec![0; (end - start + 1) as usize];
            input.read_exact(&mut bytes)?;
            Ok(bytes)
        }
    })();
    match bytes {
        Ok(bytes) => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, &file.item.mime)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{}", file.item.size),
            )
            .header(header::CONTENT_LENGTH, bytes.len())
            .header(header::CACHE_CONTROL, "no-store, private")
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_navigation_stops_at_both_ends() {
        assert_eq!(queue_target(0, 3, -1), None);
        assert_eq!(queue_target(0, 3, 1), Some(1));
        assert_eq!(queue_target(1, 3, -1), Some(0));
        assert_eq!(queue_target(1, 3, 1), Some(2));
        assert_eq!(queue_target(2, 3, 1), None);
        assert_eq!(queue_target(0, 100, 2), Some(10));
        assert_eq!(queue_target(95, 100, 2), Some(99));
        assert_eq!(queue_target(4, 100, -2), Some(0));
        assert_eq!(queue_target(0, 3, 2), Some(1));
        assert_eq!(queue_target(0, 0, 2), None);
    }

    #[test]
    fn manual_images_do_not_advance_on_a_timer() {
        assert!(!image_due(Duration::from_secs(3600), None));
        assert!(!image_due(
            Duration::from_secs(4),
            Some(Duration::from_secs(5))
        ));
        assert!(image_due(
            Duration::from_secs(5),
            Some(Duration::from_secs(5))
        ));
    }

    #[test]
    fn main_server_is_reused_only_when_reachable_from_the_lan() {
        let lan: IpAddr = "192.168.1.5".parse().unwrap();
        assert!(main_server_reachable(Some("0.0.0.0".parse().unwrap()), lan));
        assert!(main_server_reachable(Some(lan), lan));
        assert!(!main_server_reachable(Some("127.0.0.1".parse().unwrap()), lan));
        assert!(!main_server_reachable(Some("192.168.1.6".parse().unwrap()), lan));
        assert!(!main_server_reachable(None, lan));
    }

    #[tokio::test]
    async fn loopback_server_opens_a_cast_only_listener_until_stop() {
        use crate::Pairing;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use zeroize::Zeroizing;
        let folder = std::path::PathBuf::from("cast-listener-test");
        let state = AppState {
            folder: Arc::new(folder.clone()),
            active_folder: Arc::new(RwLock::new(folder)),
            read_only: false,
            hide_filenames: false,
            token: Arc::new("local".into()),
            launch_code: Default::default(),
            session_cookie: Default::default(),
            salt: Arc::new(Zeroizing::new("salt".into())),
            master_key: Arc::new(RwLock::new(None)),
            cache: Arc::new(RwLock::new(HashMap::new())),
            playback: Arc::new(RwLock::new(HashMap::new())),
            probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing {
                enabled: false,
                code: String::new(),
                expires: Instant::now(),
                failures: 0,
                phone_token: None,
            })),
            cast: Arc::new(CastState::new(true)),
        };
        // The main server pretends to listen on another loopback address, so
        // the "LAN" host below cannot reach it and needs its own listener.
        state
            .cast
            .set_main_address("127.0.0.2:4000".parse().unwrap());
        let host: IpAddr = "127.0.0.1".parse().unwrap();
        let port = media_port(&state, host).await.unwrap();
        assert_ne!(port, 4000);
        assert_eq!(media_port(&state, host).await.unwrap(), port, "listener is reused");

        async fn get(port: u16, path: &str) -> String {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            reply
        }
        assert!(get(port, "/cast/media?ticket=t&id=i").await.starts_with("HTTP/1.1 401"));
        assert!(get(port, "/api/status").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, "/").await.starts_with("HTTP/1.1 404"));

        state.cast.stop().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err());
        assert!(state.cast.media_listener.lock().await.is_none());

        let reachable = CastState::new(true);
        reachable.set_main_address("0.0.0.0:4000".parse().unwrap());
        let shared = AppState { cast: Arc::new(reachable), ..state.clone() };
        assert_eq!(media_port(&shared, host).await.unwrap(), 4000);
        assert!(shared.cast.media_listener.lock().await.is_none());
    }

    #[tokio::test]
    async fn cast_streams_selected_plain_and_encrypted_files_and_revokes_access() {
        use crate::{FileItem, Metadata, Pairing};
        use zeroize::Zeroizing;
        let folder =
            std::env::temp_dir().join(format!("privater-cast-test-{}", rand::random::<u64>()));
        std::fs::create_dir(&folder).unwrap();
        let root = Zeroizing::new([17u8; 32]);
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
        let mut files = HashMap::new();
        for encrypted in [false, true] {
            let id = if encrypted { "encrypted" } else { "plain" };
            let path = folder.join(id);
            let bytes = if encrypted {
                container::encrypt(&root, &metadata, data).unwrap()
            } else {
                data.to_vec()
            };
            std::fs::write(&path, bytes).unwrap();
            let item = FileItem {
                id: id.into(),
                filename: "video.mp4".into(),
                storage_filename: id.into(),
                mime: "video/mp4".into(),
                size: data.len() as u64,
                imported_ms: 0,
                has_thumbnail: false,
                has_contact_sheet: false,
                decryption_failed: false,
                encrypted,
                video: None,
            };
            files.insert(
                id.into(),
                CachedEntry {
                    path,
                    item,
                    thumbnail_jpeg: None,
                    contact_sheet_jpeg: None,
                    encrypted,
                },
            );
        }
        let state = AppState {
            folder: Arc::new(folder.clone()),
            active_folder: Arc::new(RwLock::new(folder.clone())),
            read_only: false,
            hide_filenames: false,
            token: Arc::new("local".into()),
            launch_code: Default::default(),
            session_cookie: Default::default(),
            salt: Arc::new(Zeroizing::new("salt".into())),
            master_key: Arc::new(RwLock::new(Some(root))),
            cache: Arc::new(RwLock::new(HashMap::new())),
            playback: Arc::new(RwLock::new(HashMap::new())),
            probes: Arc::new(RwLock::new(HashMap::new())),
            pairing: Arc::new(std::sync::Mutex::new(Pairing {
                enabled: false,
                code: String::new(),
                expires: Instant::now(),
                failures: 0,
                phone_token: None,
            })),
            cast: Arc::new(CastState::new(true)),
        };
        let receiver: SocketAddr = "192.168.1.20:1234".parse().unwrap();
        *state.cast.session.lock().await = Some(Session {
            receiver: receiver.ip(),
            ticket: "ticket".into(),
            expires: Instant::now() + Duration::from_secs(60),
            files,
            subtitles: HashMap::from([(
                "encrypted".into(),
                (b"WEBVTT\n\n".to_vec(), "und".into()),
            )]),
            client: None,
            slideshow: None,
            paused: Arc::new(AtomicBool::new(false)),
            order: vec!["encrypted".into()],
            index: 0,
            host: receiver.ip(),
            transport: String::new(),
            app_session: String::new(),
            interval: Some(Duration::from_secs(8)),
            started: Instant::now(),
            rate: 1.0,
            media_session_id: 1,
        });
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=3-6".parse().unwrap());
        for id in ["plain", "encrypted"] {
            let access = Access {
                ticket: "ticket".into(),
                id: Some(id.into()),
            };
            let result = media(
                State(state.clone()),
                ConnectInfo(receiver),
                Query(access.clone()),
                headers.clone(),
            )
            .await;
            assert_eq!(result.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(result.headers()[header::CONTENT_RANGE], "bytes 3-6/10");
            assert_eq!(result.headers()[header::CACHE_CONTROL], "no-store, private");
            assert_eq!(
                axum::body::to_bytes(result.into_body(), 100)
                    .await
                    .unwrap()
                    .as_ref(),
                b"3456"
            );
            let other = "192.168.1.21:1234".parse().unwrap();
            assert_eq!(
                media(
                    State(state.clone()),
                    ConnectInfo(other),
                    Query(access),
                    headers.clone()
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let access = Access {
            ticket: "ticket".into(),
            id: Some("encrypted".into()),
        };
        let full = media(
            State(state.clone()),
            ConnectInfo(receiver),
            Query(access.clone()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(full.into_body(), 100)
                .await
                .unwrap()
                .as_ref(),
            data
        );
        let subtitles = subtitles(
            State(state.clone()),
            ConnectInfo(receiver),
            Query(Access {
                ticket: "ticket".into(),
                id: Some("encrypted".into()),
            }),
        )
        .await;
        assert_eq!(subtitles.status(), StatusCode::OK);
        state.cast.stop().await;
        assert_eq!(
            media(
                State(state.clone()),
                ConnectInfo(receiver),
                Query(access),
                headers
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn tickets_are_scoped_to_receiver_and_expire() {
        let receiver: IpAddr = "192.168.1.20".parse().unwrap();
        let other: IpAddr = "192.168.1.21".parse().unwrap();
        let future = Instant::now() + Duration::from_secs(30);
        assert!(access_allowed(
            receiver, "secret", future, receiver, "secret"
        ));
        assert!(!access_allowed(receiver, "secret", future, other, "secret"));
        assert!(!access_allowed(
            receiver, "secret", future, receiver, "wrong"
        ));
        assert!(!access_allowed(
            receiver,
            "secret",
            Instant::now() - Duration::from_secs(1),
            receiver,
            "secret"
        ));
    }

    #[test]
    fn cast_targets_must_be_local_ipv4_addresses() {
        assert!(is_lan_device("192.168.1.20".parse().unwrap()));
        assert!(is_lan_device("10.0.0.2".parse().unwrap()));
        assert!(!is_lan_device("127.0.0.1".parse().unwrap()));
        assert!(!is_lan_device("8.8.8.8".parse().unwrap()));
        assert!(!is_lan_device("::1".parse().unwrap()));
    }

    #[test]
    fn cast_load_contains_active_webvtt_track() {
        let payload = subtitle_load_payload(
            "session",
            "http://local/video",
            "video/mp4",
            "http://local/subtitles",
            "fra",
        );
        assert_eq!(payload["sessionId"], "session");
        assert_eq!(payload["media"]["contentType"], "video/mp4");
        assert_eq!(
            payload["media"]["tracks"][0]["trackContentType"],
            "text/vtt"
        );
        assert_eq!(payload["media"]["tracks"][0]["language"], "fra");
        assert_eq!(payload["activeTrackIds"][0], 1);
    }
}
