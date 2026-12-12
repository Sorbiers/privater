use std::io::{Cursor, Read, Seek, SeekFrom, Write};

use anyhow::{Context, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"PRIVENC1";
const FORMAT_VERSION: u8 = 1;
const MEMORY_KIB: u32 = 64 * 1024;
const ITERATIONS: u32 = 3;
const LANES: u32 = 1;
const CHUNK: usize = 4 * 1024 * 1024;
const MAX_HEADER: usize = 64 * 1024;
const MAX_META: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub filename: String,
    pub mime: String,
    pub size: u64,
    pub imported_ms: u64,
    pub thumbnail_jpeg: Option<Vec<u8>>,
    #[serde(default)]
    pub contact_sheet_jpeg: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration_seconds: f64,
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u8,
    file_id: [u8; 16],
    nonce_seed: [u8; 16],
    chunk_size: u32,
    chunk_count: u64,
    plaintext_size: u64,
    metadata_ciphertext_size: u32,
}

type ParsedContainer<'a> = (Header, Vec<u8>, Cursor<&'a [u8]>);

/// Derive the one session master key from the passphrase and startup salt.
/// The caller-provided salt is hashed to a fixed-length Argon2 salt and is not persisted.
pub fn derive_master_key(passphrase: &str, salt: &str) -> Result<Zeroizing<[u8; 32]>> {
    anyhow::ensure!(!passphrase.is_empty(), "passphrase is required");
    anyhow::ensure!(!salt.is_empty(), "salt is required");
    let mut hasher = Sha256::new();
    hasher.update(b"privater startup salt v1\0");
    hasher.update(salt.as_bytes());
    let salt_digest = hasher.finalize();
    let params = Params::new(MEMORY_KIB, ITERATIONS, LANES, Some(32))
        .map_err(|error| anyhow::anyhow!("invalid Argon2 parameters: {error}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut root = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), &salt_digest[..16], &mut *root)
        .map_err(|error| anyhow::anyhow!("Argon2 failed: {error}"))?;
    Ok(root)
}

fn derive_key(root: &[u8; 32], file_id: &[u8; 16], label: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let hk = Hkdf::<Sha256>::new(None, root);
    let mut key = Zeroizing::new([0u8; 32]);
    let mut context = label.to_vec();
    context.extend_from_slice(file_id);
    hk.expand(&context, &mut *key)
        .map_err(|_| anyhow::anyhow!("HKDF expansion failed"))?;
    Ok(key)
}

fn nonce(seed: &[u8; 16], section: u32, index: u32) -> XNonce {
    let mut value = [0u8; 24];
    value[..16].copy_from_slice(seed);
    value[16..20].copy_from_slice(&section.to_le_bytes());
    value[20..].copy_from_slice(&index.to_le_bytes());
    *XNonce::from_slice(&value)
}

pub fn encrypt(root: &[u8; 32], metadata: &Metadata, plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut file_id = [0u8; 16];
    let mut nonce_seed = [0u8; 16];
    rand::rng().fill_bytes(&mut file_id);
    rand::rng().fill_bytes(&mut nonce_seed);
    let meta_plain = serde_json::to_vec(metadata)?;
    anyhow::ensure!(meta_plain.len() <= MAX_META, "metadata is too large");
    let chunk_count = plaintext.len().div_ceil(CHUNK) as u64;
    anyhow::ensure!(chunk_count <= u32::MAX as u64, "file is too large");
    let header = Header {
        version: FORMAT_VERSION,
        file_id,
        nonce_seed,
        chunk_size: CHUNK as u32,
        chunk_count,
        plaintext_size: plaintext.len() as u64,
        metadata_ciphertext_size: (meta_plain.len() + 16) as u32,
    };
    let header_bytes = serde_json::to_vec(&header)?;
    anyhow::ensure!(header_bytes.len() <= MAX_HEADER, "header is too large");
    let metadata_key = derive_key(root, &file_id, b"privater metadata v1")?;
    let content_key = derive_key(root, &file_id, b"privater content v1")?;
    let metadata_cipher = XChaCha20Poly1305::new_from_slice(metadata_key.as_ref())?;
    let content_cipher = XChaCha20Poly1305::new_from_slice(content_key.as_ref())?;
    let encrypted_meta = metadata_cipher
        .encrypt(
            &nonce(&nonce_seed, 0, 0),
            Payload {
                msg: &meta_plain,
                aad: &header_bytes,
            },
        )
        .map_err(|_| anyhow::anyhow!("metadata encryption failed"))?;
    let mut output =
        Vec::with_capacity(12 + header_bytes.len() + encrypted_meta.len() + plaintext.len());
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    output.extend_from_slice(&header_bytes);
    output.extend_from_slice(&encrypted_meta);
    for (index, chunk) in plaintext.chunks(CHUNK).enumerate() {
        let mut aad = header_bytes.clone();
        aad.extend_from_slice(&(index as u32).to_le_bytes());
        let encrypted = content_cipher
            .encrypt(
                &nonce(&nonce_seed, 1, index as u32),
                Payload {
                    msg: chunk,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("content encryption failed"))?;
        output.extend_from_slice(&(encrypted.len() as u32).to_le_bytes());
        output.extend_from_slice(&encrypted);
    }
    Ok(output)
}

fn parse(bytes: &[u8]) -> Result<ParsedContainer<'_>> {
    anyhow::ensure!(bytes.len() >= 12, "truncated container");
    anyhow::ensure!(&bytes[..8] == MAGIC, "not a Privater file");
    let header_len = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
    anyhow::ensure!(header_len <= MAX_HEADER, "invalid header size");
    anyhow::ensure!(bytes.len() >= 12 + header_len, "truncated container");
    let header_bytes = bytes[12..12 + header_len].to_vec();
    let header: Header =
        serde_json::from_slice(&header_bytes).context("unsupported container format")?;
    anyhow::ensure!(
        header.version == FORMAT_VERSION,
        "unsupported container version"
    );
    anyhow::ensure!(
        header.chunk_size as usize == CHUNK,
        "unsupported chunk size"
    );
    anyhow::ensure!(
        header.metadata_ciphertext_size as usize <= MAX_META + 16,
        "invalid metadata size"
    );
    let mut cursor = Cursor::new(bytes);
    cursor.set_position((12 + header_len) as u64);
    Ok((header, header_bytes, cursor))
}

pub fn decrypt_metadata(root: &[u8; 32], bytes: &[u8]) -> Result<Metadata> {
    let (header, header_bytes, mut cursor) = parse(bytes)?;
    let mut encrypted = vec![0; header.metadata_ciphertext_size as usize];
    cursor.read_exact(&mut encrypted)?;
    let key = derive_key(root, &header.file_id, b"privater metadata v1")?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())?;
    let plain = cipher
        .decrypt(
            &nonce(&header.nonce_seed, 0, 0),
            Payload {
                msg: &encrypted,
                aad: &header_bytes,
            },
        )
        .map_err(|_| anyhow::anyhow!("authentication failed (wrong passphrase or salt)"))?;
    Ok(serde_json::from_slice(&plain)?)
}

/// Authenticate metadata and the requested content chunks without reading the full container.
pub fn decrypt_range<R: Read + Seek>(
    root: &[u8; 32],
    reader: &mut R,
    start: u64,
    end: u64,
) -> Result<Vec<u8>> {
    let mut prefix = [0u8; 12];
    reader.read_exact(&mut prefix)?;
    anyhow::ensure!(&prefix[..8] == MAGIC, "not a Privater file");
    let len = u32::from_le_bytes(prefix[8..].try_into()?) as usize;
    anyhow::ensure!(len <= MAX_HEADER, "invalid header size");
    let mut header_bytes = vec![0; len];
    reader.read_exact(&mut header_bytes)?;
    let header: Header = serde_json::from_slice(&header_bytes)?;
    anyhow::ensure!(
        header.version == FORMAT_VERSION && header.chunk_size as usize == CHUNK,
        "unsupported format"
    );
    anyhow::ensure!(
        header.metadata_ciphertext_size as usize <= MAX_META + 16,
        "invalid metadata size"
    );
    anyhow::ensure!(
        header.chunk_count == header.plaintext_size.div_ceil(CHUNK as u64)
            && header.chunk_count <= u32::MAX as u64,
        "invalid chunk count"
    );
    let mut encrypted_meta = vec![0; header.metadata_ciphertext_size as usize];
    reader.read_exact(&mut encrypted_meta)?;
    let metadata_key = derive_key(root, &header.file_id, b"privater metadata v1")?;
    let metadata_cipher = XChaCha20Poly1305::new_from_slice(metadata_key.as_ref())?;
    let metadata = metadata_cipher
        .decrypt(
            &nonce(&header.nonce_seed, 0, 0),
            Payload {
                msg: &encrypted_meta,
                aad: &header_bytes,
            },
        )
        .map_err(|_| anyhow::anyhow!("metadata authentication failed"))?;
    let metadata: Metadata = serde_json::from_slice(&metadata)?;
    anyhow::ensure!(
        metadata.size == header.plaintext_size && start <= end && end < header.plaintext_size,
        "invalid range"
    );
    let data_start = 12u64 + len as u64 + header.metadata_ciphertext_size as u64;
    let expected_len = data_start
        .checked_add(header.plaintext_size)
        .and_then(|x| x.checked_add(header.chunk_count * 20))
        .context("invalid size")?;
    anyhow::ensure!(
        reader.seek(SeekFrom::End(0))? == expected_len,
        "invalid container length"
    );
    let content_key = derive_key(root, &header.file_id, b"privater content v1")?;
    let cipher = XChaCha20Poly1305::new_from_slice(content_key.as_ref())?;
    let mut output = Vec::with_capacity((end - start + 1) as usize);
    for index in start / CHUNK as u64..=end / CHUNK as u64 {
        reader.seek(SeekFrom::Start(data_start + index * (CHUNK as u64 + 20)))?;
        let mut len_bytes = [0u8; 4];
        reader.read_exact(&mut len_bytes)?;
        let plaintext_len =
            (header.plaintext_size - index * CHUNK as u64).min(CHUNK as u64) as usize;
        anyhow::ensure!(
            u32::from_le_bytes(len_bytes) as usize == plaintext_len + 16,
            "invalid chunk size"
        );
        let mut encrypted = vec![0; plaintext_len + 16];
        reader.read_exact(&mut encrypted)?;
        let mut aad = header_bytes.clone();
        aad.extend_from_slice(&(index as u32).to_le_bytes());
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    &nonce(&header.nonce_seed, 1, index as u32),
                    Payload {
                        msg: &encrypted,
                        aad: &aad,
                    },
                )
                .map_err(|_| anyhow::anyhow!("chunk authentication failed"))?,
        );
        let base = index * CHUNK as u64;
        let from = start.saturating_sub(base) as usize;
        let to = ((end - base + 1) as usize).min(plain.len());
        output.extend_from_slice(&plain[from..to]);
    }
    Ok(output)
}

pub fn decrypt(root: &[u8; 32], bytes: &[u8]) -> Result<(Metadata, Vec<u8>)> {
    let (header, header_bytes, mut cursor) = parse(bytes)?;
    let mut encrypted_meta = vec![0; header.metadata_ciphertext_size as usize];
    cursor.read_exact(&mut encrypted_meta)?;
    let metadata_key = derive_key(root, &header.file_id, b"privater metadata v1")?;
    let content_key = derive_key(root, &header.file_id, b"privater content v1")?;
    let metadata_cipher = XChaCha20Poly1305::new_from_slice(metadata_key.as_ref())?;
    let content_cipher = XChaCha20Poly1305::new_from_slice(content_key.as_ref())?;
    let meta_plain = metadata_cipher
        .decrypt(
            &nonce(&header.nonce_seed, 0, 0),
            Payload {
                msg: &encrypted_meta,
                aad: &header_bytes,
            },
        )
        .map_err(|_| anyhow::anyhow!("authentication failed (wrong passphrase or salt)"))?;
    let metadata: Metadata = serde_json::from_slice(&meta_plain)?;
    let mut plaintext = Vec::with_capacity(header.plaintext_size as usize);
    for index in 0..header.chunk_count {
        let mut len = [0u8; 4];
        cursor.read_exact(&mut len).context("truncated container")?;
        let encrypted_len = u32::from_le_bytes(len) as usize;
        anyhow::ensure!(encrypted_len <= CHUNK + 16, "invalid chunk length");
        let mut encrypted = vec![0; encrypted_len];
        cursor
            .read_exact(&mut encrypted)
            .context("truncated container")?;
        let mut aad = header_bytes.clone();
        aad.extend_from_slice(&(index as u32).to_le_bytes());
        let chunk = content_cipher
            .decrypt(
                &nonce(&header.nonce_seed, 1, index as u32),
                Payload {
                    msg: &encrypted,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("authentication failed (wrong passphrase or salt)"))?;
        plaintext.write_all(&chunk)?;
    }
    anyhow::ensure!(
        cursor.position() == bytes.len() as u64,
        "container has trailing data"
    );
    anyhow::ensure!(
        plaintext.len() as u64 == header.plaintext_size,
        "plaintext length mismatch"
    );
    Ok((metadata, plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> Metadata {
        Metadata {
            filename: "photo.png".into(),
            mime: "image/png".into(),
            size: 5,
            imported_ms: 1,
            thumbnail_jpeg: None,
            contact_sheet_jpeg: None,
            video: None,
        }
    }

    #[test]
    fn round_trip_requires_both_passphrase_and_salt() {
        let root = derive_master_key("correct horse", "family-vault").unwrap();
        let encrypted = encrypt(&root, &metadata(), b"hello").unwrap();
        assert_eq!(decrypt(&root, &encrypted).unwrap().1, b"hello");
        let wrong_pass = derive_master_key("wrong", "family-vault").unwrap();
        let wrong_salt = derive_master_key("correct horse", "other-vault").unwrap();
        assert!(decrypt(&wrong_pass, &encrypted).is_err());
        assert!(decrypt(&wrong_salt, &encrypted).is_err());
    }

    #[test]
    fn video_metadata_round_trips_and_older_metadata_stays_readable() {
        let old = serde_json::to_vec(&metadata()).unwrap();
        assert!(serde_json::from_slice::<Metadata>(&old)
            .unwrap()
            .video
            .is_none());
        let mut video = metadata();
        video.video = Some(VideoInfo {
            width: 1920,
            height: 1080,
            duration_seconds: 18.5,
        });
        let root = derive_master_key("pass", "salt").unwrap();
        let encrypted = encrypt(&root, &video, b"hello").unwrap();
        let info = decrypt_metadata(&root, &encrypted).unwrap().video.unwrap();
        assert_eq!(
            (info.width, info.height, info.duration_seconds),
            (1920, 1080, 18.5)
        );
    }

    #[test]
    fn each_self_contained_file_has_unique_ciphertext() {
        let root = derive_master_key("pass", "salt").unwrap();
        let first = encrypt(&root, &metadata(), b"abc").unwrap();
        let second = encrypt(&root, &metadata(), b"abc").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            decrypt_metadata(&root, &first).unwrap().filename,
            "photo.png"
        );
    }

    #[test]
    fn tampering_is_detected() {
        let root = derive_master_key("pass", "salt").unwrap();
        let mut encrypted = encrypt(&root, &metadata(), b"abc").unwrap();
        let last = encrypted.len() - 1;
        encrypted[last] ^= 1;
        assert!(decrypt(&root, &encrypted).is_err());
    }

    #[test]
    fn range_reads_authenticate_each_chunk_and_handle_boundaries() {
        let root = derive_master_key("pass", "salt").unwrap();
        let data: Vec<u8> = (0..CHUNK + 100).map(|i| (i % 251) as u8).collect();
        let mut meta = metadata();
        meta.size = data.len() as u64;
        let encrypted = encrypt(&root, &meta, &data).unwrap();
        let start = CHUNK - 20;
        let end = CHUNK + 30;
        assert_eq!(
            decrypt_range(
                &root,
                &mut Cursor::new(&encrypted),
                start as u64,
                end as u64
            )
            .unwrap(),
            data[start..=end]
        );
        let mut damaged = encrypted.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        assert!(
            decrypt_range(&root, &mut Cursor::new(&damaged), CHUNK as u64, end as u64).is_err()
        );
        assert!(decrypt_range(
            &root,
            &mut Cursor::new(&encrypted),
            data.len() as u64,
            data.len() as u64
        )
        .is_err());
    }
}
