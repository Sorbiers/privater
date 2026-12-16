#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

pub(crate) async fn video_subtitles(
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

pub(crate) fn probe_state(state: &AppState) -> AppState {
    let mut state = state.clone();
    state.playback = state.probes.clone();
    state
}

pub(crate) fn probe_cookie_path(response: &mut Response, id: &str) {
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

pub(crate) async fn start_probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mut response =
        start_playback(State(probe_state(&state)), headers, AxumPath(id.clone())).await;
    probe_cookie_path(&mut response, &id);
    response
}

pub(crate) async fn stop_probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mut response =
        stop_playback(State(probe_state(&state)), headers, AxumPath(id.clone())).await;
    probe_cookie_path(&mut response, &id);
    response
}

pub(crate) async fn probe_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    playback_content(State(probe_state(&state)), headers, AxumPath(id)).await
}

pub(crate) async fn start_playback(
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

pub(crate) async fn stop_playback(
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

pub(crate) fn playback_range(value: Option<&str>, size: u64) -> Option<(u64, u64)> {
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

pub(crate) async fn playback_content(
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
