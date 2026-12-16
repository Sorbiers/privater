#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextFileResponse {
    pub(crate) filename: String,
    pub(crate) storage_filename: String,
    pub(crate) mime: String,
    pub(crate) encrypted: bool,
    pub(crate) text: String,
}

#[derive(Deserialize)]
pub(crate) struct TextFileUpdate {
    pub(crate) text: String,
}

pub(crate) const MAX_TEXT_BYTES: usize = 5 * 1024 * 1024;

pub(crate) fn supported_text_file(filename: &str) -> bool {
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

pub(crate) async fn text_get(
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

pub(crate) async fn text_put(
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
