#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

/// Header the web app sends with every API request. A page from another
/// origin cannot add it without a CORS preflight, which Privater never
/// grants, so cookie-authenticated requests cannot be forged cross-site
/// (other ports on 127.0.0.1 count as the same *site* for SameSite).
pub(crate) const REQUEST_HEADER: &str = "x-privater";
/// The local session cookie outlives a browser restart; the token itself
/// changes on every Privater start.
pub(crate) const LOCAL_SESSION_MAX_AGE: u32 = 7 * 24 * 60 * 60;

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// The credential presented: a bearer token, or the session cookie together
/// with the anti-forgery request header.
pub(crate) fn credential<'a>(headers: &'a HeaderMap, state: &AppState) -> Option<&'a str> {
    bearer(headers).or_else(|| {
        let name = state.session_cookie.get()?;
        headers
            .contains_key(REQUEST_HEADER)
            .then(|| cookie_value(headers, name))
            .flatten()
    })
}

/// The laptop's own session (may unlock); phone sessions are not.
pub(crate) fn local_session(headers: &HeaderMap, state: &AppState) -> bool {
    credential(headers, state).is_some_and(|v| v == state.token.as_str())
}

pub(crate) fn authorized(headers: &HeaderMap, state: &AppState) -> bool {
    credential(headers, state).is_some_and(|v| {
        v == state.token.as_str()
            || state
                .pairing
                .lock()
                .ok()
                .and_then(|pairing| pairing.phone_token.clone())
                .is_some_and(|token| token == v)
    })
}

pub(crate) fn session_cookie_header(state: &AppState, value: &str, max_age: Option<u32>) -> Option<String> {
    let name = state.session_cookie.get()?;
    let max_age = max_age.map(|seconds| format!("; Max-Age={seconds}")).unwrap_or_default();
    Some(format!("{name}={value}; HttpOnly; SameSite=Strict; Path=/{max_age}"))
}

#[derive(Deserialize)]
pub(crate) struct LoginQuery {
    pub(crate) code: Option<String>,
}

/// Exchange the one-time launch code for the local session cookie and
/// redirect to the app, so the address bar and history never hold a
/// reusable credential.
pub(crate) async fn login(State(state): State<AppState>, Query(query): Query<LoginQuery>) -> Response {
    let accepted = query.code.is_some_and(|code| {
        state.launch_code.lock().is_ok_and(|mut launch| {
            let matches = launch.as_deref() == Some(code.as_str());
            if matches {
                *launch = None;
            }
            matches
        })
    });
    let mut response = Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/")
        .header(header::CACHE_CONTROL, "no-store")
        .header("Referrer-Policy", "no-referrer");
    if accepted {
        if let Some(cookie) =
            session_cookie_header(&state, &state.token, Some(LOCAL_SESSION_MAX_AGE))
        {
            response = response.header(header::SET_COOKIE, cookie);
        }
    }
    response.body(Body::empty()).unwrap()
}

#[derive(Deserialize)]
pub(crate) struct PairRequest {
    pub(crate) code: String,
}

pub(crate) async fn pair_phone(State(state): State<AppState>, Json(body): Json<PairRequest>) -> Response {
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
    let Some(cookie) = session_cookie_header(&state, &token, None) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::SET_COOKIE, cookie)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap()
}

pub(crate) fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
}
