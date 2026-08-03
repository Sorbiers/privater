use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use glob::{glob, Pattern};
use privater::container::{self, Metadata};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ConflictPolicy {
    Rename,
    Overwrite,
    Skip,
}

#[derive(Debug, Parser)]
#[command(version, about = "Decrypt Privater containers")]
struct Cli {
    /// Outer container glob, or an original-filename mask such as <vault-folder>\*.png.
    source_mask: String,
    /// Destination folder for recovered plaintext files.
    destination: PathBuf,
    /// Vault salt used when the files were encrypted.
    #[arg(long)]
    salt: String,
    /// Behavior when a recovered destination already exists.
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
    let root = container::derive_master_key(&passphrase, &cli.salt)?;

    let direct: Vec<PathBuf> = glob(&cli.source_mask)
        .context("invalid source mask")?
        .filter_map(Result::ok)
        .filter(|path| path.is_file())
        .collect();
    let inner_filter = if direct.is_empty() {
        Some(inner_candidates(&cli.source_mask)?)
    } else {
        None
    };
    let candidates = inner_filter
        .as_ref()
        .map(|(paths, _)| paths.clone())
        .unwrap_or(direct);
    anyhow::ensure!(
        !candidates.is_empty(),
        "source mask matched no encrypted files"
    );

    let mut decrypted_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failures = Vec::new();
    for source in candidates {
        match decrypt_container(&source, &root) {
            Ok((metadata, plaintext)) => {
                if let Some((_, pattern)) = &inner_filter {
                    if !pattern.matches(&metadata.filename) {
                        continue;
                    }
                }
                match output_path(&destination, &metadata.filename, cli.conflict) {
                    Some(output) => match commit(
                        &output,
                        &plaintext,
                        matches!(cli.conflict, ConflictPolicy::Overwrite),
                    ) {
                        Ok(()) => {
                            decrypted_count += 1;
                            println!("decrypted: {} -> {}", source.display(), output.display());
                        }
                        Err(error) => {
                            eprintln!("failed: {}: {error:#}", source.display());
                            failures.push(source);
                        }
                    },
                    None => {
                        skipped_count += 1;
                        println!("skipped: {}", source.display());
                    }
                }
            }
            Err(error) => {
                eprintln!("failed: {}: {error:#}", source.display());
                failures.push(source);
            }
        }
    }
    println!(
        "complete: {decrypted_count} decrypted, {skipped_count} skipped, {} failed",
        failures.len()
    );
    anyhow::ensure!(failures.is_empty(), "one or more files failed");
    anyhow::ensure!(
        decrypted_count + skipped_count > 0,
        "no encrypted file matched the original-filename mask"
    );
    Ok(())
}

fn inner_candidates(mask: &str) -> Result<(Vec<PathBuf>, Pattern)> {
    let mask_path = Path::new(mask);
    let folder = mask_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pattern = Pattern::new(
        mask_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("*"),
    )?;
    let paths = fs::read_dir(folder)?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("enc"))
        })
        .collect();
    Ok((paths, pattern))
}

fn decrypt_container(source: &Path, root: &[u8; 32]) -> Result<(Metadata, Vec<u8>)> {
    let bytes = fs::read(source)?;
    container::decrypt(root, &bytes)
}

fn safe_name(name: &str) -> String {
    let leaf = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let cleaned: String = leaf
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

fn output_path(folder: &Path, name: &str, policy: ConflictPolicy) -> Option<PathBuf> {
    let name = safe_name(name);
    let first = folder.join(&name);
    if !first.exists() || matches!(policy, ConflictPolicy::Overwrite) {
        return Some(first);
    }
    if matches!(policy, ConflictPolicy::Skip) {
        return None;
    }
    let path = Path::new(&name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let extension = path.extension().and_then(|value| value.to_str());
    for number in 2.. {
        let candidate = extension.map_or_else(
            || format!("{stem} ({number})"),
            |ext| format!("{stem} ({number}).{ext}"),
        );
        let output = folder.join(candidate);
        if !output.exists() {
            return Some(output);
        }
    }
    unreachable!()
}

fn commit(destination: &Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    let folder = destination.parent().context("destination has no parent")?;
    let partial = folder.join(format!(
        ".privater-decrypt-{}.partial",
        rand::random::<u64>()
    ));
    fs::write(&partial, bytes)?;
    let backup = if overwrite && destination.exists() {
        let backup = folder.join(format!(
            ".privater-decrypt-{}.backup",
            rand::random::<u64>()
        ));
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
