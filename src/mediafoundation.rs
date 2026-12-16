//! Video frame extraction through Windows Media Foundation.
//!
//! Uses the codecs that ship with Windows (the same ones Explorer uses for
//! thumbnails), so no FFmpeg is needed for common formats. Frames are decoded
//! in memory with `IMFSourceReader`; nothing is written to disk and the shell
//! thumbnail cache is not touched.

use std::{path::Path, sync::OnceLock};

use image::RgbImage;
use windows::{
    core::{Interface, GUID, HSTRING},
    Win32::{
        Media::MediaFoundation::*,
        System::{
            Com::{
                CoInitializeEx, CoUninitialize,
                StructuredStorage::{
                    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                },
                COINIT_MULTITHREADED,
            },
            LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            Variant::{VT_I8, VT_UI8},
        },
    },
};

/// Frames and properties read from one video.
pub struct VideoFrames {
    pub width: u32,
    pub height: u32,
    /// Zero when the container does not report a duration.
    pub duration_seconds: f64,
    /// Decoded frames in presentation order; may be shorter than requested.
    pub frames: Vec<RgbImage>,
}

const FIRST_VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
/// Upper bound on samples decoded forward from a keyframe to reach a target time.
const MAX_FORWARD_SAMPLES: usize = 120;

/// COM + Media Foundation initialisation for the current thread.
struct Session {
    uninitialize_com: bool,
}

impl Session {
    fn start() -> Option<Self> {
        // S_OK and S_FALSE both require a matching CoUninitialize. A thread that
        // already uses another apartment model still works with Media Foundation.
        let uninitialize_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        if unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.is_err() {
            if uninitialize_com {
                unsafe { CoUninitialize() };
            }
            return None;
        }
        Some(Self { uninitialize_com })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.uninitialize_com {
                CoUninitialize();
            }
        }
    }
}

/// Whether Media Foundation can be started (it is missing on Windows N/KN
/// editions without the Media Feature Pack). Cached after the first call.
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        // The DLLs are delay-loaded (see build.rs): calling into a missing one
        // would crash, so confirm both load from System32 first.
        let loaded = ["mfplat.dll", "mfreadwrite.dll"].iter().all(|dll| unsafe {
            LoadLibraryExW(&HSTRING::from(*dll), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok()
        });
        loaded && Session::start().is_some()
    })
}

/// Read video properties and `count` frames spread evenly over the duration
/// (frame `i` is taken at `(i + 0.5) / count` of the length).
pub fn read_frames(video: &Path, count: usize) -> Option<VideoFrames> {
    if !available() {
        return None;
    }
    let _session = Session::start()?;
    let reader = open_reader(video).ok()?;
    let (width, height) = frame_size(&reader).ok()?;
    let duration_100ns = unsafe { reader.GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION) }
        .ok()
        .and_then(|value| propvariant_u64(&value))
        .unwrap_or(0);

    let mut frames = Vec::with_capacity(count);
    for index in 0..count {
        let target = if duration_100ns == 0 {
            0
        } else {
            ((duration_100ns as f64) * (index as f64 + 0.5) / count as f64) as i64
        };
        if index > 0 && duration_100ns == 0 {
            break;
        }
        let position = propvariant_i64(target);
        if unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &position) }.is_err() && index > 0 {
            break;
        }
        match read_frame_at(&reader, target) {
            Some(frame) => frames.push(frame),
            None => break,
        }
    }
    if frames.is_empty() && count > 0 {
        return None;
    }
    Some(VideoFrames {
        width,
        height,
        duration_seconds: duration_100ns as f64 / 10_000_000.0,
        frames,
    })
}

/// Read only the frame size and duration.
pub fn read_info(video: &Path) -> Option<VideoFrames> {
    read_frames(video, 0)
}

fn propvariant_i64(value: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                Anonymous: PROPVARIANT_0_0_0 { hVal: value },
                ..Default::default()
            }),
        },
    }
}

fn propvariant_u64(value: &PROPVARIANT) -> Option<u64> {
    let inner = unsafe { &value.Anonymous.Anonymous };
    (inner.vt == VT_UI8).then(|| unsafe { inner.Anonymous.uhVal })
}

/// Media Foundation treats its argument as a URL and rejects verbatim paths
/// (`\\?\C:\...`, as returned by `canonicalize`), so convert them back.
fn url_path(video: &Path) -> String {
    let text = video.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = text.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        text.into_owned()
    }
}

fn open_reader(video: &Path) -> windows::core::Result<IMFSourceReader> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(windows::core::Error::empty)?;
        // Lets the reader convert decoded YUV frames to RGB32 for us.
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(url_path(video)), &attributes)?;
        reader.SetStreamSelection(ALL_STREAMS, false.into())?;
        reader.SetStreamSelection(FIRST_VIDEO_STREAM, true.into())?;
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &media_type)?;
        Ok(reader)
    }
}

/// Visible frame size: the minimum display aperture when present (it excludes
/// codec padding such as 1080 → 1088), otherwise the full frame.
fn visible_area(
    media_type: &IMFMediaType,
) -> windows::core::Result<(u32, u32, u32, u32, u32, u32)> {
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE)? };
    let (frame_width, frame_height) = ((packed >> 32) as u32, packed as u32);
    let mut area = MFVideoArea::default();
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut area as *mut MFVideoArea).cast::<u8>(),
            std::mem::size_of::<MFVideoArea>(),
        )
    };
    let aperture = unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }
        .ok()
        .and_then(|()| {
            let (x, y) = (area.OffsetX.value, area.OffsetY.value);
            let (width, height) = (area.Area.cx, area.Area.cy);
            (x >= 0
                && y >= 0
                && width > 0
                && height > 0
                && x as i64 + width as i64 <= frame_width as i64
                && y as i64 + height as i64 <= frame_height as i64)
                .then_some((x as u32, y as u32, width as u32, height as u32))
        });
    let (x, y, width, height) = aperture.unwrap_or((0, 0, frame_width, frame_height));
    Ok((frame_width, frame_height, x, y, width, height))
}

fn frame_size(reader: &IMFSourceReader) -> windows::core::Result<(u32, u32)> {
    let media_type = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM)? };
    let (_, _, _, _, width, height) = visible_area(&media_type)?;
    Ok((width, height))
}

/// Decode forward from the current position to the first frame at or after
/// `target` (100 ns units), falling back to the last frame decoded.
fn read_frame_at(reader: &IMFSourceReader, target: i64) -> Option<RgbImage> {
    let mut last = None;
    for _ in 0..MAX_FORWARD_SAMPLES {
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    FIRST_VIDEO_STREAM,
                    0,
                    None,
                    Some(&mut flags as *mut u32),
                    Some(&mut timestamp as *mut i64),
                    Some(&mut sample as *mut Option<IMFSample>),
                )
                .ok()?;
        }
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 | MF_SOURCE_READERF_ERROR.0 as u32) != 0
        {
            break;
        }
        let Some(sample) = sample else { continue };
        last = Some(sample);
        if timestamp >= target {
            break;
        }
    }
    sample_to_image(reader, &last?).ok()
}

fn sample_to_image(
    reader: &IMFSourceReader,
    sample: &IMFSample,
) -> windows::core::Result<RgbImage> {
    let media_type = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM)? };
    let (frame_width, frame_height, x0, y0, width, height) = visible_area(&media_type)?;
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };

    let mut image = RgbImage::new(width, height);
    let mut copy = |scan0: *const u8, pitch: isize| {
        for y in 0..height {
            let row = unsafe { scan0.offset((y0 + y) as isize * pitch).add(x0 as usize * 4) };
            let row = unsafe { std::slice::from_raw_parts(row, width as usize * 4) };
            for (x, bgra) in row.chunks_exact(4).enumerate() {
                image.put_pixel(x as u32, y, image::Rgb([bgra[2], bgra[1], bgra[0]]));
            }
        }
    };

    // Prefer IMF2DBuffer: it reports the real pitch, negative for bottom-up images.
    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        unsafe { buffer2d.Lock2D(&mut scan0, &mut pitch)? };
        if !scan0.is_null() && pitch.unsigned_abs() >= frame_width * 4 {
            copy(scan0, pitch as isize);
        }
        unsafe { buffer2d.Unlock2D()? };
        return Ok(image);
    }

    let stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|value| value as i32)
        .unwrap_or((frame_width * 4) as i32);
    let mut data = std::ptr::null_mut();
    let mut length = 0u32;
    unsafe { buffer.Lock(&mut data, None, Some(&mut length))? };
    let needed = stride.unsigned_abs() as u64 * frame_height as u64;
    if !data.is_null() && stride.unsigned_abs() >= frame_width * 4 && length as u64 >= needed {
        // A negative default stride means the first row is stored last.
        let scan0 = if stride < 0 {
            unsafe { data.add((frame_height as usize - 1) * stride.unsigned_abs() as usize) }
        } else {
            data
        };
        copy(scan0, stride as isize);
    }
    unsafe { buffer.Unlock()? };
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_paths_become_plain_paths() {
        assert_eq!(url_path(Path::new(r"\\?\C:\v\a.mp4")), r"C:\v\a.mp4");
        assert_eq!(
            url_path(Path::new(r"\\?\UNC\srv\share\a.mp4")),
            r"\\srv\share\a.mp4"
        );
        assert_eq!(url_path(Path::new(r"D:\a.mp4")), r"D:\a.mp4");
    }
}
