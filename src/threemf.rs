use std::io::{Cursor, Read, Seek};

const RELATIONSHIP: &str =
    "http://schemas.openxmlformats.org/package/2006/relationships/metadata/thumbnail";
const RELS_NAMESPACE: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const MAX_RELS: u64 = 256 * 1024;
const MAX_THUMBNAIL: u64 = 8 * 1024 * 1024;

pub fn is_3mf(filename: &str) -> bool {
    std::path::Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("3mf"))
}

/// Read the package thumbnail without extracting files to disk.
pub fn thumbnail<R: Read + Seek>(input: R) -> Option<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(input).ok()?;
    let target = (|| {
        let rels = zip.by_name("_rels/.rels").ok()?;
        if rels.size() > MAX_RELS {
            return None;
        }
        let mut xml = String::new();
        rels.take(MAX_RELS + 1).read_to_string(&mut xml).ok()?;
        if xml.len() as u64 > MAX_RELS {
            return None;
        }
        let document = roxmltree::Document::parse(&xml).ok()?;
        let relationship = document.descendants().find(|node| {
            node.has_tag_name((RELS_NAMESPACE, "Relationship"))
                && node.attribute("Type") == Some(RELATIONSHIP)
                && !node
                    .attribute("TargetMode")
                    .is_some_and(|value| value.eq_ignore_ascii_case("External"))
        })?;
        let raw = relationship.attribute("Target")?;
        let decoded = percent_encoding::percent_decode_str(raw)
            .decode_utf8()
            .ok()?;
        let path = decoded.trim_start_matches('/');
        if path.is_empty()
            || path.contains(['\\', ':', '?', '#'])
            || path
                .split('/')
                .any(|part| part == ".." || part == "." || part.is_empty())
        {
            return None;
        }
        Some(path.to_owned())
    })();
    let paths = target
        .as_deref()
        .map(|path| vec![path])
        .unwrap_or_else(|| vec!["Metadata/thumbnail.png", "Metadata/plate_1.png"]);
    for path in paths {
        let Ok(image) = zip.by_name(path) else {
            continue;
        };
        if image.size() > MAX_THUMBNAIL {
            continue;
        }
        let mut bytes = Vec::new();
        if image
            .take(MAX_THUMBNAIL + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_THUMBNAIL
        {
            continue;
        }
        let Ok(reader) = image::ImageReader::new(Cursor::new(&bytes)).with_guessed_format() else {
            continue;
        };
        if !matches!(
            reader.format(),
            Some(image::ImageFormat::Png | image::ImageFormat::Jpeg)
        ) {
            continue;
        }
        let Ok((width, height)) = reader.into_dimensions() else {
            continue;
        };
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 25_000_000 {
            continue;
        }
        let Ok(decoded) = image::load_from_memory(&bytes) else {
            continue;
        };
        let mut output = Cursor::new(Vec::new());
        if decoded
            .thumbnail(640, 480)
            .write_to(&mut output, image::ImageFormat::Jpeg)
            .is_ok()
        {
            return Some(output.into_inner());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn archive(rels: &str, name: &str) -> Vec<u8> {
        let mut image = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(10, 10)
            .write_to(&mut image, image::ImageFormat::Png)
            .unwrap();
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("_rels/.rels", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(rels.as_bytes()).unwrap();
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(image.get_ref()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_relationship_target_and_rejects_external() {
        let rels = format!("<Relationships xmlns='{RELS_NAMESPACE}'><Relationship Target='/Metadata/plate%201.png' Type='{RELATIONSHIP}'/></Relationships>");
        let bytes = archive(&rels, "Metadata/plate 1.png");
        assert!(image::load_from_memory(&thumbnail(Cursor::new(bytes)).unwrap()).is_ok());
        let external = format!("<Relationships xmlns='{RELS_NAMESPACE}'><Relationship Target='https://example.com/image.png' TargetMode='External' Type='{RELATIONSHIP}'/></Relationships>");
        assert!(thumbnail(Cursor::new(archive(&external, "other.png"))).is_none());
        assert!(thumbnail(Cursor::new(b"not a zip")).is_none());
    }
}
