use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use glob::glob;
use image::ImageFormat;
use privater::container::{self, Metadata};
use privater::video::{probe_video_info, video_previews};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ConflictPolicy {
    Rename,
    Overwrite,
    Skip,
}

#[derive(Debug, Parser)]
#[command(version, about = "Encrypt files into portable Privater containers")]
struct Cli {
    /// Source glob, for example <source-folder>\*.png. Quote it in shells that expand globs.
    source_mask: String,
    /// Destination folder for encrypted containers.
    destination: PathBuf,
    /// Vault salt. The same value is required when decrypting these files.
    #[arg(long)]
    salt: String,
    /// Store deterministic 24-character hashed outer filenames.
    #[arg(long)]
    hide_filenames: bool,
    /// Behavior when the calculated destination already exists.
    #[arg(long, value_enum, default_value_t = ConflictPolicy::Rename)]
    conflict: ConflictPolicy,
    /// Read the passphrase from a UTF-8 file instead of prompting. Protect and delete this file securely.
    #[arg(long)]
    passphrase_file: Option<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    fs::create_dir_all(&cli.destination).context("could not create destination folder")?;
    let destination = cli.destination.canonicalize()?;
    let passphrase = if let Some(path) = &cli.passphrase_file {
        Zeroizing::new(
            fs::read_to_string(path)?
                .trim_end_matches(['\r', '\n'])
                .to_owned(),
        )
    } else {
        Zeroizing::new(rpassword::prompt_password("Passphrase: ")?)
    };
    anyhow::ensure!(!passphrase.is_empty(), "passphrase is required");
    if cli.passphrase_file.is_none() {
        let confirmation = Zeroizing::new(rpassword::prompt_password("Confirm passphrase: ")?);
        anyhow::ensure!(
            passphrase.as_str() == confirmation.as_str(),
            "passphrases do not match"
        );
    }

    let root = container::derive_master_key(&passphrase, &cli.salt)?;
    if let Some(path) = encrypted_files(&destination).first() {
        container::decrypt_metadata(&root, &fs::read(path)?)
            .context("passphrase and salt do not unlock the destination vault")?;
    }
    let sources: Vec<PathBuf> = glob(&cli.source_mask)
        .context("invalid source mask")?
        .filter_map(Result::ok)
        .filter(|path| path.is_file())
        .collect();
    anyhow::ensure!(!sources.is_empty(), "source mask matched no files");
    let has_videos = sources
        .iter()
        .any(|path| mime_guess::from_path(path).first_or_octet_stream().type_() == "video");
    if has_videos {
        if let Some(reason) = privater::video::previews_unavailable_reason() {
            eprintln!(
                "warning: videos will be encrypted without previews: {reason}. \
                 Put ffmpeg.exe and ffprobe.exe next to encrypt_files.exe to enable them"
            );
        }
    }

    let mut encrypted_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failures = Vec::new();
    for source in sources {
        match encrypt_one(
            &source,
            &destination,
            &root,
            cli.hide_filenames,
            cli.conflict,
        ) {
            Ok(Some(output)) => {
                encrypted_count += 1;
                println!("encrypted: {} -> {}", source.display(), output.display());
            }
            Ok(None) => {
                skipped_count += 1;
                println!("skipped: {}", source.display());
            }
            Err(error) => {
                eprintln!("failed: {}: {error:#}", source.display());
                failures.push(source);
            }
        }
    }
    println!(
        "complete: {encrypted_count} encrypted, {skipped_count} skipped, {} failed",
        failures.len()
    );
    anyhow::ensure!(failures.is_empty(), "one or more files failed");
    Ok(())
}

fn encrypted_files(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("enc"))
        })
        .collect()
}

fn encrypt_one(
    source: &Path,
    destination: &Path,
    root: &[u8; 32],
    hide: bool,
    policy: ConflictPolicy,
) -> Result<Option<PathBuf>> {
    let requested_name = safe_name(
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
    );
    let (output, resolved_name) = destination_path(destination, &requested_name, hide, policy)?;
    let Some(output) = output else {
        return Ok(None);
    };
    let plaintext = fs::read(source)?;
    let mime = mime_guess::from_path(&resolved_name)
        .first_or_octet_stream()
        .to_string();
    let video_previews = if mime.starts_with("video/") {
        // In memory only: no plaintext previews are left on disk.
        video_previews(source)
    } else {
        None
    };
    let is_3mf = privater::threemf::is_3mf(&resolved_name);
    let metadata = Metadata {
        filename: resolved_name,
        mime: mime.clone(),
        size: plaintext.len() as u64,
        imported_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        thumbnail_jpeg: if is_3mf {
            privater::threemf::thumbnail(Cursor::new(&plaintext))
        } else if mime.starts_with("image/") {
            thumbnail(&plaintext)
        } else {
            video_previews
                .as_ref()
                .map(|preview| preview.thumbnail_jpeg.clone())
        },
        contact_sheet_jpeg: video_previews.map(|preview| preview.contact_sheet_jpeg),
        video: if mime.starts_with("video/") {
            probe_video_info(source)
        } else {
            None
        },
    };
    let encrypted = container::encrypt(root, &metadata, &plaintext)?;
    commit(
        &output,
        &encrypted,
        matches!(policy, ConflictPolicy::Overwrite),
    )?;
    Ok(Some(output))
}

fn thumbnail(bytes: &[u8]) -> Option<Vec<u8>> {
    let image = image::load_from_memory(bytes).ok()?;
    if image.width() as u64 * image.height() as u64 > 100_000_000 {
        return None;
    }
    let mut output = Cursor::new(Vec::new());
    image
        .thumbnail(640, 480)
        .write_to(&mut output, ImageFormat::Jpeg)
        .ok()?;
    Some(output.into_inner())
}

fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect();
    if cleaned.trim_matches(['.', ' ']).is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

fn storage_path(folder: &Path, name: &str, hide: bool) -> PathBuf {
    if hide {
        let digest = format!("{:x}", Sha256::digest(name.to_lowercase().as_bytes()));
        folder.join(format!("{}.enc", &digest[..24]))
    } else {
        folder.join(format!("{name}.enc"))
    }
}

fn destination_path(
    folder: &Path,
    name: &str,
    hide: bool,
    policy: ConflictPolicy,
) -> Result<(Option<PathBuf>, String)> {
    let first = storage_path(folder, name, hide);
    if !first.exists() || matches!(policy, ConflictPolicy::Overwrite) {
        return Ok((Some(first), name.to_owned()));
    }
    if matches!(policy, ConflictPolicy::Skip) {
        return Ok((None, name.to_owned()));
    }
    let source = Path::new(name);
    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let extension = source.extension().and_then(|value| value.to_str());
    for number in 2.. {
        let candidate = extension.map_or_else(
            || format!("{stem} ({number})"),
            |ext| format!("{stem} ({number}).{ext}"),
        );
        let path = storage_path(folder, &candidate, hide);
        if !path.exists() {
            return Ok((Some(path), candidate));
        }
    }
    unreachable!()
}

fn commit(destination: &Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    let folder = destination.parent().context("destination has no parent")?;
    let partial = folder.join(format!(".privater-{}.partial", rand::random::<u64>()));
    fs::write(&partial, bytes)?;
    let backup = if overwrite && destination.exists() {
        let backup = folder.join(format!(".privater-{}.backup", rand::random::<u64>()));
        fs::rename(destination, &backup)?;
        Some(backup)
    } else {
        None
    };
    if let Err(error) = fs::rename(&partial, destination) {
        let _ = fs::remove_file(&partial);
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, destination);
        }
        return Err(error.into());
    }
    if let Some(backup) = backup {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}
