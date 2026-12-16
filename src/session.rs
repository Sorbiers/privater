#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    pub(crate) locked: bool,
    pub(crate) read_only: bool,
    pub(crate) vault_name: String,
    pub(crate) folder_title: Option<String>,
    pub(crate) cast_enabled: bool,
    pub(crate) can_unlock: bool,
}

#[derive(Deserialize)]
pub(crate) struct UnlockRequest {
    pub(crate) passphrase: String,
}

pub(crate) async fn active_key(state: &AppState) -> Option<Zeroizing<[u8; 32]>> {
    state
        .master_key
        .read()
        .await
        .as_ref()
        .map(|key| Zeroizing::new(**key))
}

pub(crate) async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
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
        can_unlock: local_session(&headers, &state),
    })
    .into_response()
}

pub(crate) async fn unlock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UnlockRequest>,
) -> Response {
    if !local_session(&headers, &state) {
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

pub(crate) async fn lock(State(state): State<AppState>, headers: HeaderMap) -> Response {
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

pub(crate) async fn refresh(State(state): State<AppState>, headers: HeaderMap) -> Response {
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
