use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::UNIX_EPOCH,
};

use crate::container::VideoInfo;
use image::{
    imageops::{self, FilterType},
    DynamicImage, ImageFormat, RgbImage,
};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct VideoPreviews {
    pub thumbnail_jpeg: Vec<u8>,
    pub contact_sheet_jpeg: Vec<u8>,
}

/// Resolve an FFmpeg tool, preferring a copy shipped next to the executable
/// (`<exe dir>\ffmpeg.exe`, `<exe dir>\ffmpeg\ffmpeg.exe` or
/// `<exe dir>\ffmpeg\bin\ffmpeg.exe`) and falling back to `PATH`.
fn tool_path(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .and_then(|dir| {
            [
                dir.join(&file),
                dir.join("ffmpeg").join(&file),
                dir.join("ffmpeg").join("bin").join(&file),
            ]
            .into_iter()
            .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(name))
}

fn ffmpeg() -> Command {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    Command::new(PATH.get_or_init(|| tool_path("ffmpeg")))
}

fn ffprobe() -> Command {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    Command::new(PATH.get_or_init(|| tool_path("ffprobe")))
}

/// Check one tool by running it with an option every supported build understands.
/// Very old builds (for example ones without `-hide_banner`) are rejected.
fn check_tool(name: &str, mut command: Command) -> Result<(), String> {
    match command.args(["-hide_banner", "-version"]).output() {
        Err(_) => Err(format!(
            "{name} was not found next to the executable or in PATH"
        )),
        Ok(output) if !output.status.success() => Err(format!(
            "{} does not work or is too old",
            tool_path(name).display()
        )),
        Ok(_) => Ok(()),
    }
}

/// Why FFmpeg-based video previews are disabled, or `None` when they are available.
/// The result is computed once and cached.
fn ffmpeg_unavailable_reason() -> Option<&'static str> {
    static REASON: OnceLock<Option<String>> = OnceLock::new();
    REASON
        .get_or_init(|| {
            check_tool("ffmpeg", ffmpeg())
                .and_then(|()| check_tool("ffprobe", ffprobe()))
                .err()
        })
        .as_deref()
}

fn commands_available() -> bool {
    ffmpeg_unavailable_reason().is_none()
}

#[cfg(windows)]
fn media_foundation_available() -> bool {
    crate::mediafoundation::available()
}

#[cfg(not(windows))]
fn media_foundation_available() -> bool {
    false
}

/// Why video previews cannot be generated at all, or `None` when at least one
/// backend works: Windows Media Foundation first, FFmpeg as the fallback.
pub fn previews_unavailable_reason() -> Option<String> {
    if media_foundation_available() {
        return None;
    }
    let ffmpeg = ffmpeg_unavailable_reason()?;
    Some(format!(
        "Windows Media Foundation is not available and {ffmpeg}"
    ))
}

const SHEET_COLUMNS: u32 = 4;
const SHEET_FRAMES: usize = 16;
const TILE: (u32, u32) = (320, 180);
const THUMBNAIL: (u32, u32) = (640, 360);

/// Scale `frame` to fit `size` keeping its aspect ratio, centred on black.
fn letterbox(frame: &RgbImage, (width, height): (u32, u32)) -> RgbImage {
    let scale = f64::min(
        width as f64 / frame.width().max(1) as f64,
        height as f64 / frame.height().max(1) as f64,
    );
    let fitted_width = ((frame.width() as f64 * scale).round() as u32).clamp(1, width);
    let fitted_height = ((frame.height() as f64 * scale).round() as u32).clamp(1, height);
    let fitted = imageops::resize(frame, fitted_width, fitted_height, FilterType::Triangle);
    let mut canvas = RgbImage::new(width, height);
    imageops::overlay(
        &mut canvas,
        &fitted,
        ((width - fitted_width) / 2) as i64,
        ((height - fitted_height) / 2) as i64,
    );
    canvas
}

fn encode_jpeg(image: RgbImage) -> Option<Vec<u8>> {
    let mut encoded = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image)
        .write_to(&mut encoded, ImageFormat::Jpeg)
        .ok()?;
    Some(encoded.into_inner())
}

/// Build the 4x4 contact sheet (1280x720) and a 640x360 thumbnail from frames
/// decoded in memory by Windows Media Foundation.
#[cfg(windows)]
fn media_foundation_previews(video: &Path) -> Option<VideoPreviews> {
    let read = crate::mediafoundation::read_frames(video, SHEET_FRAMES)?;
    let mut sheet = RgbImage::new(
        TILE.0 * SHEET_COLUMNS,
        TILE.1 * SHEET_FRAMES as u32 / SHEET_COLUMNS,
    );
    for (index, frame) in read.frames.iter().enumerate() {
        let index = index as u32;
        imageops::overlay(
            &mut sheet,
            &letterbox(frame, TILE),
            ((index % SHEET_COLUMNS) * TILE.0) as i64,
            ((index / SHEET_COLUMNS) * TILE.1) as i64,
        );
    }
    // Same representative frame as the FFmpeg path: first tile of the third row.
    let representative = read.frames.get(8).or(read.frames.last())?;
    Some(VideoPreviews {
        thumbnail_jpeg: encode_jpeg(letterbox(representative, THUMBNAIL))?,
        contact_sheet_jpeg: encode_jpeg(sheet)?,
    })
}

#[cfg(not(windows))]
fn media_foundation_previews(_video: &Path) -> Option<VideoPreviews> {
    None
}

/// FFmpeg fallback for formats Windows cannot decode. The contact sheet is
/// read from FFmpeg's standard output, so nothing is written to disk.
fn ffmpeg_previews(video: &Path) -> Option<VideoPreviews> {
    if !commands_available() {
        return None;
    }
    let duration = probe_duration(video)?;
    let frame_rate = 16.0 / duration.max(0.1);
    let filter = format!("fps={frame_rate:.10},scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2:color=black,tile=4x4");
    let output = ffmpeg()
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video)
        .args([
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "mjpeg",
            "pipe:1",
        ])
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    previews_from_contact_sheet(output.stdout)
}

/// Generate video previews in memory without writing anything to disk:
/// Windows Media Foundation first, then FFmpeg. Failure is silent.
pub fn video_previews(video: &Path) -> Option<VideoPreviews> {
    media_foundation_previews(video).or_else(|| ffmpeg_previews(video))
}

/// Generate or load disposable video previews. Failure is intentionally silent to callers.
pub fn cached_video_previews(video: &Path, cache_folder: &Path) -> Option<VideoPreviews> {
    let metadata = fs::metadata(video).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let key = format!(
        "{:x}",
        Sha256::digest(format!("{}:{}:{modified}", video.display(), metadata.len()).as_bytes())
    );
    let contact = cache_folder.join(format!("{key}.contact.jpg"));
    let thumbnail = cache_folder.join(format!("{key}.thumb.jpg"));
    if let Some(previews) = read_pair(&thumbnail, &contact) {
        return Some(previews);
    }
    let previews = video_previews(video)?;
    fs::create_dir_all(cache_folder).ok()?;
    let temporary = cache_folder.join(format!(".{key}.partial.jpg"));
    fs::write(&thumbnail, &previews.thumbnail_jpeg).ok()?;
    fs::write(&temporary, &previews.contact_sheet_jpeg).ok()?;
    fs::rename(&temporary, &contact).ok()?;
    Some(previews)
}

fn previews_from_contact_sheet(contact_sheet_jpeg: Vec<u8>) -> Option<VideoPreviews> {
    let image = image::load_from_memory(&contact_sheet_jpeg).ok()?;
    if image.width() < 320 || image.height() < 540 {
        return None;
    }
    let representative = image.crop_imm(0, 180 * 2, 320, 180).thumbnail(640, 360);
    let mut encoded = Cursor::new(Vec::new());
    representative
        .write_to(&mut encoded, ImageFormat::Jpeg)
        .ok()?;
    Some(VideoPreviews {
        thumbnail_jpeg: encoded.into_inner(),
        contact_sheet_jpeg,
    })
}

fn probe_duration(video: &Path) -> Option<f64> {
    let output = ffprobe()
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

pub fn probe_video_info(video: &Path) -> Option<VideoInfo> {
    #[cfg(windows)]
    if let Some(read) = crate::mediafoundation::read_info(video) {
        if read.width > 0 && read.height > 0 && read.duration_seconds > 0.0 {
            return Some(VideoInfo {
                width: read.width,
                height: read.height,
                duration_seconds: read.duration_seconds,
            });
        }
    }
    if !commands_available() {
        return None;
    }
    let output = ffprobe()
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "json",
        ])
        .arg(video)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let stream = json.get("streams")?.as_array()?.first()?;
    let width = u32::try_from(stream.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(stream.get("height")?.as_u64()?).ok()?;
    let duration_seconds: f64 = json
        .get("format")?
        .get("duration")?
        .as_str()?
        .parse()
        .ok()?;
    if width == 0 || height == 0 || !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return None;
    }
    Some(VideoInfo {
        width,
        height,
        duration_seconds,
    })
}

fn read_pair(thumbnail: &PathBuf, contact: &PathBuf) -> Option<VideoPreviews> {
    Some(VideoPreviews {
        thumbnail_jpeg: fs::read(thumbnail).ok()?,
        contact_sheet_jpeg: fs::read(contact).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual check against real files: set PRIVATER_TEST_VIDEOS to a folder of
    /// videos; previews are written next to them as `<name>.thumb.jpg` and
    /// `<name>.contact.jpg`. Skipped when the variable is not set.
    #[cfg(windows)]
    #[test]
    fn media_foundation_previews_for_test_videos() {
        let Ok(folder) = std::env::var("PRIVATER_TEST_VIDEOS") else {
            return;
        };
        for entry in fs::read_dir(folder).unwrap() {
            // Canonical (verbatim \\?\) paths, as the server passes them.
            let path = entry.unwrap().path().canonicalize().unwrap();
            let is_video = mime_guess::from_path(&path).first_or_octet_stream().type_() == "video";
            if !is_video {
                continue;
            }
            let info = probe_video_info(&path);
            let previews = media_foundation_previews(&path)
                .unwrap_or_else(|| panic!("no previews for {}", path.display()));
            let thumbnail = image::load_from_memory(&previews.thumbnail_jpeg).unwrap();
            let contact = image::load_from_memory(&previews.contact_sheet_jpeg).unwrap();
            assert_eq!((thumbnail.width(), thumbnail.height()), THUMBNAIL);
            assert_eq!((contact.width(), contact.height()), (1280, 720));
            println!("{}: {info:?}", path.display());
            fs::write(path.with_extension("thumb.jpg"), &previews.thumbnail_jpeg).unwrap();
            fs::write(
                path.with_extension("contact.jpg"),
                &previews.contact_sheet_jpeg,
            )
            .unwrap();
        }
    }

    #[test]
    fn ffmpeg_contact_sheet_when_available() {
        if !commands_available() {
            return;
        }
        let folder =
            std::env::temp_dir().join(format!("privater-video-test-{}", rand::random::<u64>()));
        fs::create_dir_all(&folder).unwrap();
        let video = folder.join("test.mp4");
        let status = ffmpeg()
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=12",
                "-t",
                "2",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .status()
            .unwrap();
        assert!(status.success());
        let previews =
            cached_video_previews(&video, &folder.join("cache")).expect("video previews");
        let thumbnail = image::load_from_memory(&previews.thumbnail_jpeg).unwrap();
        let contact = image::load_from_memory(&previews.contact_sheet_jpeg).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (640, 360));
        assert_eq!((contact.width(), contact.height()), (1280, 720));
        let _ = fs::remove_dir_all(folder);
    }
}
