//! Server tests (handlers, sessions, playback, uploads).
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
        token: Arc::new("local".into()), launch_code: Default::default(), session_cookie: Default::default(), salt: Arc::new(Zeroizing::new("salt".into())), master_key: Arc::new(RwLock::new(Some(root))),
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

fn session_test_state() -> AppState {
    let folder = PathBuf::from("session-test");
    let state = AppState {
        folder: Arc::new(folder.clone()), active_folder: Arc::new(RwLock::new(folder)), read_only: false, hide_filenames: false,
        token: Arc::new("local-token".into()), launch_code: Arc::new(std::sync::Mutex::new(Some("launch-code".into()))), session_cookie: Default::default(),
        salt: Arc::new(Zeroizing::new("salt".into())), master_key: Arc::new(RwLock::new(None)),
        cache: Arc::new(RwLock::new(HashMap::new())), playback: Arc::new(RwLock::new(HashMap::new())), probes: Arc::new(RwLock::new(HashMap::new())),
        pairing: Arc::new(std::sync::Mutex::new(Pairing { enabled: false, code: String::new(), expires: std::time::Instant::now(), failures: 0, phone_token: None })), cast: Arc::new(casting::CastState::new(false)),
    };
    state.session_cookie.set("privater_session_1234".into()).unwrap();
    state
}

#[tokio::test]
async fn launch_code_is_exchanged_once_for_an_http_only_cookie() {
    let state = session_test_state();
    let first = login(State(state.clone()), Query(LoginQuery { code: Some("launch-code".into()) })).await;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(first.headers()[header::LOCATION], "/");
    let cookie = first.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("privater_session_1234=local-token;"));
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let again = login(State(state.clone()), Query(LoginQuery { code: Some("launch-code".into()) })).await;
    assert!(again.headers().get(header::SET_COOKIE).is_none());
    let wrong = login(State(session_test_state()), Query(LoginQuery { code: Some("guess".into()) })).await;
    assert!(wrong.headers().get(header::SET_COOKIE).is_none());
}

#[test]
fn session_cookie_requires_the_request_header() {
    let state = session_test_state();
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, "other=1; privater_session_1234=local-token".parse().unwrap());
    assert!(!authorized(&headers, &state), "cookie alone must not authenticate");
    headers.insert(REQUEST_HEADER, "1".parse().unwrap());
    assert!(authorized(&headers, &state) && local_session(&headers, &state));
    let mut wrong_port = HeaderMap::new();
    wrong_port.insert(header::COOKIE, "privater_session_9999=local-token".parse().unwrap());
    wrong_port.insert(REQUEST_HEADER, "1".parse().unwrap());
    assert!(!authorized(&wrong_port, &state));
    let mut bearer = HeaderMap::new();
    bearer.insert(header::AUTHORIZATION, "Bearer local-token".parse().unwrap());
    assert!(authorized(&bearer, &state));
}

#[tokio::test]
async fn pdf_upload_keeps_thumbnail_inside_encrypted_container() {
    use axum::extract::FromRequest;
    let folder = std::env::temp_dir().join(format!("privater-pdf-test-{}", rand::random::<u64>()));
    std::fs::create_dir(&folder).unwrap();
    let root = Zeroizing::new([19u8; 32]);
    let state = AppState {
        folder: Arc::new(folder.clone()), active_folder: Arc::new(RwLock::new(folder.clone())),
        read_only: false, hide_filenames: false, token: Arc::new("local".into()), launch_code: Default::default(), session_cookie: Default::default(),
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
        token: Arc::new("local-secret".into()), launch_code: Default::default(), session_cookie: Default::default(),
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
    state.session_cookie.set("privater_session_1".into()).unwrap();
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
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    let cookie = result.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let session = cookie.split(';').next().unwrap();
    let token = session.split_once('=').unwrap().1;
    assert!(token.len() >= 32);
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, session.parse().unwrap());
    headers.insert(REQUEST_HEADER, "1".parse().unwrap());
    assert!(authorized(&headers, &state));
    assert!(!local_session(&headers, &state), "a phone must not be able to unlock");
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
        token: Arc::new("test-token".into()), launch_code: Default::default(), session_cookie: Default::default(),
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
