//! Format compatibility: containers written by an earlier release must keep
//! decrypting. The files in `tests/fixtures/format-v1/` were produced once by
//! `generate_format_v1_fixtures` and must never be regenerated or edited:
//! if these tests fail, a change broke existing user files.
//!
//! To add fixtures for a new format version, write a new generator and folder;
//! leave the old ones untouched.

use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

use privater::container::{self, Metadata, VideoInfo};

const PASSPHRASE: &str = "fixture passphrase";
const SALT: &str = "fixture-salt";
/// Argon2id root key for PASSPHRASE/SALT. Pins the key derivation parameters.
const ROOT_KEY_HEX: &str = "d1e3474eeca0a2ae0f67b3e1c1cef5287773a72f613643ce1a77e439c9fa5e5c";
const CHUNK: usize = 4 * 1024 * 1024;

fn folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1")
}

fn root() -> [u8; 32] {
    *container::derive_master_key(PASSPHRASE, SALT).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Deterministic content so the plaintext need not be stored.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u32).wrapping_mul(31).wrapping_add(seed as u32) as u8)
        .collect()
}

struct Fixture {
    file: &'static str,
    metadata: Metadata,
    content: Vec<u8>,
}

fn fixtures() -> Vec<Fixture> {
    let text =
        b"Privater format v1 fixture\nUnicode: \xd0\x9f\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82\n"
            .to_vec();
    let large = pattern(CHUNK + 100, 7);
    let video = pattern(4096, 3);
    vec![
        Fixture {
            file: "text.enc",
            metadata: Metadata {
                filename: "notes \u{2014} \u{043f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}.txt"
                    .into(),
                mime: "text/plain".into(),
                size: text.len() as u64,
                imported_ms: 1_700_000_000_000,
                thumbnail_jpeg: None,
                contact_sheet_jpeg: None,
                video: None,
            },
            content: text,
        },
        Fixture {
            file: "two-chunks.enc",
            metadata: Metadata {
                filename: "archive.bin".into(),
                mime: "application/octet-stream".into(),
                size: large.len() as u64,
                imported_ms: 1_700_000_000_001,
                thumbnail_jpeg: None,
                contact_sheet_jpeg: None,
                video: None,
            },
            content: large,
        },
        Fixture {
            file: "video.enc",
            metadata: Metadata {
                filename: "clip.mp4".into(),
                mime: "video/mp4".into(),
                size: video.len() as u64,
                imported_ms: 1_700_000_000_002,
                thumbnail_jpeg: Some(pattern(300, 1)),
                contact_sheet_jpeg: Some(pattern(500, 2)),
                video: Some(VideoInfo {
                    width: 1920,
                    height: 1080,
                    duration_seconds: 12.5,
                }),
            },
            content: video,
        },
    ]
}

fn assert_same_metadata(actual: &Metadata, expected: &Metadata) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn key_derivation_is_unchanged() {
    assert_eq!(hex(&root()), ROOT_KEY_HEX);
}

#[test]
fn format_v1_fixtures_decrypt() {
    let root = root();
    for fixture in fixtures() {
        let bytes = fs::read(folder().join(fixture.file))
            .unwrap_or_else(|error| panic!("{}: {error}", fixture.file));
        let metadata = container::decrypt_metadata(&root, &bytes).unwrap();
        assert_same_metadata(&metadata, &fixture.metadata);
        let (metadata, content) = container::decrypt(&root, &bytes).unwrap();
        assert_same_metadata(&metadata, &fixture.metadata);
        assert!(
            content == fixture.content,
            "{}: content differs",
            fixture.file
        );
        let last = fixture.content.len() as u64 - 1;
        let start = last.saturating_sub(150);
        let range = container::decrypt_range(&root, &mut Cursor::new(&bytes), start, last).unwrap();
        assert!(
            range == fixture.content[start as usize..],
            "{}: range differs",
            fixture.file
        );
    }
}

#[test]
fn format_v1_fixtures_reject_wrong_keys() {
    let wrong = container::derive_master_key(PASSPHRASE, "other-salt").unwrap();
    for fixture in fixtures() {
        let bytes = fs::read(folder().join(fixture.file)).unwrap();
        assert!(container::decrypt_metadata(&wrong, &bytes).is_err());
    }
}

/// Writes the fixtures. Run once with `cargo test --test format_compat -- --ignored`;
/// existing files are never overwritten.
#[test]
#[ignore]
fn generate_format_v1_fixtures() {
    let root = root();
    fs::create_dir_all(folder()).unwrap();
    for fixture in fixtures() {
        let path = folder().join(fixture.file);
        if path.exists() {
            continue;
        }
        let bytes = container::encrypt(&root, &fixture.metadata, &fixture.content).unwrap();
        fs::write(path, bytes).unwrap();
    }
    println!("root key: {}", hex(&root));
}
