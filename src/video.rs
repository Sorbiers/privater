use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::UNIX_EPOCH,
};

use image::ImageFormat;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct VideoPreviews {
    pub thumbnail_jpeg: Vec<u8>,
    pub contact_sheet_jpeg: Vec<u8>,
}

/// Generate or load disposable video previews. Failure is intentionally silent to callers.
pub fn cached_video_previews(video: &Path, cache_folder: &Path) -> Option<VideoPreviews> {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    if !*AVAILABLE.get_or_init(|| {
        Command::new("ffmpeg").arg("-version").output().is_ok()
            && Command::new("ffprobe").arg("-version").output().is_ok()
    }) {
        return None;
    }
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
    fs::create_dir_all(cache_folder).ok()?;
    let duration = probe_duration(video)?;
    let temporary = cache_folder.join(format!(".{key}.partial.jpg"));
    let frame_rate = 16.0 / duration.max(0.1);
    let filter = format!("fps={frame_rate:.10},scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2:color=black,tile=4x4");
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(video)
        .args(["-vf", &filter, "-frames:v", "1"])
        .arg(&temporary)
        .status()
        .ok()?;
    if !status.success() {
        let _ = fs::remove_file(&temporary);
        return None;
    }
    let bytes = fs::read(&temporary).ok()?;
    let image = image::load_from_memory(&bytes).ok()?;
    let representative = image.crop_imm(0, 180 * 2, 320, 180).thumbnail(640, 360);
    let mut encoded = Cursor::new(Vec::new());
    representative
        .write_to(&mut encoded, ImageFormat::Jpeg)
        .ok()?;
    fs::write(&thumbnail, encoded.get_ref()).ok()?;
    fs::rename(&temporary, &contact).ok()?;
    read_pair(&thumbnail, &contact)
}

fn probe_duration(video: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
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

fn read_pair(thumbnail: &PathBuf, contact: &PathBuf) -> Option<VideoPreviews> {
    Some(VideoPreviews {
        thumbnail_jpeg: fs::read(thumbnail).ok()?,
        contact_sheet_jpeg: fs::read(contact).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_contact_sheet_when_available() {
        if Command::new("ffmpeg").arg("-version").output().is_err()
            || Command::new("ffprobe").arg("-version").output().is_err()
        {
            return;
        }
        let folder =
            std::env::temp_dir().join(format!("privater-video-test-{}", rand::random::<u64>()));
        fs::create_dir_all(&folder).unwrap();
        let video = folder.join("test.mp4");
        let status = Command::new("ffmpeg")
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
