#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

pub(crate) fn safe_name(name: &str) -> String {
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
pub(crate) fn id_for(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("{:x}", Sha256::digest(name.as_bytes()))
}
pub(crate) const FOLDER_META_FILENAME: &str = ".meta.json.enc";

pub(crate) fn candidates(folder: &Path) -> Vec<PathBuf> {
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
pub(crate) fn is_encrypted_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("enc"))
}
pub(crate) fn find_by_id(folder: &Path, id: &str) -> Option<PathBuf> {
    candidates(folder).into_iter().find(|p| id_for(p) == id)
}
pub(crate) fn index_vault(folder: &Path, root: &[u8; 32]) -> Result<HashMap<String, CachedEntry>> {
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

pub(crate) async fn replace_index(state: &AppState, root: &[u8; 32]) -> Result<()> {
    let folder = state.active_folder.read().await.clone();
    replace_index_at(state, folder, root).await
}

pub(crate) async fn replace_index_at(state: &AppState, folder: PathBuf, root: &[u8; 32]) -> Result<()> {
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

pub(crate) fn make_thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    let image = image::load_from_memory(bytes).ok()?;
    if image.width() as u64 * image.height() as u64 > 100_000_000 {
        return None;
    }
    let thumb = image.thumbnail(640, 480);
    let mut out = Cursor::new(Vec::new());
    thumb.write_to(&mut out, ImageFormat::Jpeg).ok()?;
    Some(out.into_inner())
}

pub(crate) fn storage_path(folder: &Path, name: &str, hide_filenames: bool) -> PathBuf {
    if hide_filenames {
        let normalized = name.to_lowercase();
        let digest = format!("{:x}", Sha256::digest(normalized.as_bytes()));
        folder.join(format!("{}.enc", &digest[..24]))
    } else {
        folder.join(format!("{name}.enc"))
    }
}

pub(crate) fn destination_path(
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

pub(crate) async fn decrypted(state: &AppState, id: &str) -> Result<(Metadata, Vec<u8>)> {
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

pub(crate) fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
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

pub(crate) fn bytes_response(bytes: Vec<u8>, mime: &str, disposition: Option<&str>) -> Response {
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

pub(crate) fn url_encode(value: &str) -> String {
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
