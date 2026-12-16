#![allow(unused_imports)]
// Shares the crate root's imports and items.
use crate::*;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) folder: Arc<PathBuf>,
    pub(crate) active_folder: Arc<RwLock<PathBuf>>,
    pub(crate) read_only: bool,
    pub(crate) hide_filenames: bool,
    pub(crate) token: Arc<String>,
    /// One-time code in the launch URL, exchanged for the session cookie.
    pub(crate) launch_code: Arc<std::sync::Mutex<Option<String>>>,
    /// Session cookie name; includes the port so several instances on
    /// 127.0.0.1 (cookies ignore ports) do not overwrite each other.
    pub(crate) session_cookie: Arc<std::sync::OnceLock<String>>,
    pub(crate) salt: Arc<Zeroizing<String>>,
    pub(crate) master_key: Arc<RwLock<Option<Zeroizing<[u8; 32]>>>>,
    pub(crate) cache: Arc<RwLock<HashMap<String, CachedEntry>>>,
    pub(crate) playback: Arc<RwLock<HashMap<String, (String, std::time::Instant)>>>,
    pub(crate) probes: Arc<RwLock<HashMap<String, (String, std::time::Instant)>>>,
    pub(crate) pairing: Arc<std::sync::Mutex<Pairing>>,
    pub(crate) cast: Arc<casting::CastState>,
}

pub(crate) struct Pairing {
    pub(crate) enabled: bool,
    pub(crate) code: String,
    pub(crate) expires: std::time::Instant,
    pub(crate) failures: u8,
    pub(crate) phone_token: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CachedEntry {
    pub(crate) path: PathBuf,
    pub(crate) item: FileItem,
    pub(crate) thumbnail_jpeg: Option<Vec<u8>>,
    pub(crate) contact_sheet_jpeg: Option<Vec<u8>>,
    pub(crate) encrypted: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileItem {
    pub(crate) id: String,
    pub(crate) filename: String,
    pub(crate) storage_filename: String,
    pub(crate) mime: String,
    pub(crate) size: u64,
    pub(crate) imported_ms: u64,
    pub(crate) has_thumbnail: bool,
    pub(crate) has_contact_sheet: bool,
    pub(crate) decryption_failed: bool,
    pub(crate) encrypted: bool,
    pub(crate) video: Option<VideoInfo>,
}
