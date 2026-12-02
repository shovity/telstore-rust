//! `telstore join <manifest>`: the offline half of restore. The chunks and the manifest were
//! downloaded by hand; every guarantee restore makes still holds, because the manifest makes
//! them, not the chat.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cipher::{ChunkCipher, Opened};
use crate::cli::Options;
use crate::commands::Deps;
use crate::commands::restore::exists;
use crate::fsio::write_exactly;
use crate::interrupt;
use crate::js::stringify;
use crate::manifest::{Manifest, ManifestChunk, chunk_file_name, parse_manifest, safe_out_name};
use crate::password::{UnlockOptions, unlock_manifest};
use crate::progress::{Progress, bytes};
use crate::state::resolve_path;

/// A 1800MB chunk is a couple of hundred reads; one buffer reused for every chunk.
const COPY_SIZE: usize = 8 * 1024 * 1024;

/// The id becomes part of a path and comes from a file a person can edit: anything with a
/// separator or a leading dot would read chunks from somewhere other than beside the manifest.
fn assert_plain_id(id: Option<&Value>) -> Result<String> {
    if let Some(Value::String(text)) = id
        && !text.is_empty()
        && !text.starts_with('.')
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        return Ok(text.clone());
    }
    bail!(
        "The manifest gives {} as its backup id, which is not a plain name, so telstore cannot tell which files \
         beside it are its chunks.",
        stringify(id)
    )
}

fn read_manifest(manifest_path: &str, absolute: &Path) -> Result<Manifest> {
    let bytes = match std::fs::read(absolute) {
        Ok(bytes) => bytes,
        Err(err) => bail!(
            "Cannot read the manifest {manifest_path}: {}",
            node_message(&err, "open", Path::new(manifest_path))
        ),
    };
    parse_manifest(&bytes)
}

/// Node's wording of a failed open (`ENOENT: no such file or directory, open '…'`) for the two
/// common causes; anything rarer is said in the system's own words.
fn node_message(err: &std::io::Error, syscall: &str, path: &Path) -> String {
    let text = match err.kind() {
        std::io::ErrorKind::NotFound => "no such file or directory",
        std::io::ErrorKind::PermissionDenied => "permission denied",
        _ => return err.to_string(),
    };
    format!(
        "{}: {text}, {syscall} '{}'",
        crate::sources::io_code(err),
        path.display()
    )
}

fn base_name(file: &Path) -> String {
    file.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Presence and length of every chunk, checked before a byte is written, with every fault named
/// in one message: a download that missed three files should cost one more trip, not three.
fn check_chunk_files(manifest: &Manifest, id: &str, files: &[PathBuf], dir: &str) -> Result<()> {
    let mut missing = Vec::new();
    let mut wrong = Vec::new();

    for (chunk, file) in manifest.chunks.iter().zip(files) {
        let name = base_name(file);
        let meta = match std::fs::metadata(file) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing.push(name);
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        if !meta.is_file() {
            wrong.push(format!("{name} is not a file."));
        } else if meta.len() != chunk.size {
            wrong.push(format!(
                "{name} has {} bytes, the manifest records {} bytes.",
                meta.len(),
                chunk.size
            ));
        }
    }

    if missing.is_empty() && wrong.is_empty() {
        return Ok(());
    }

    let mut lines = vec![format!("Cannot join {id}:")];

    if !missing.is_empty() {
        lines.push(format!(
            "{} of {} chunks are not in {dir}:",
            missing.len(),
            manifest.chunks.len()
        ));
        lines.extend(missing.iter().map(|name| format!("  {name}")));
    }

    lines.extend(wrong);
    lines.push(
        "Download them from the chat into that folder under exactly these names and run join again. A browser that \
         saved a name twice may have added \" (1)\" to it."
            .into(),
    );

    bail!(lines.join("\n"))
}

struct Copy<'a> {
    file: &'a Path,
    out: &'a File,
    offset: u64,
    chunk: &'a ManifestChunk,
    count: usize,
    buffer: &'a mut [u8],
    progress: &'a Progress,
    cipher: Option<ChunkCipher>,
    plain_sha256: Option<&'a str>,
}

/// Copies one chunk file into place, hashing exactly the bytes copied: the file is read now,
/// not when it was stat'd, so the length is checked again. An encrypted chunk file holds
/// ciphertext, hashed against the manifest; the plaintext written is hashed against the seal.
fn copy_chunk(copy: Copy) -> Result<()> {
    let Copy {
        file,
        out,
        offset,
        chunk,
        count,
        buffer,
        progress,
        cipher,
        plain_sha256,
    } = copy;
    let name = base_name(file);
    let mut source = File::open(file)?;
    let mut hash = Sha256::new();
    let mut plain = cipher.as_ref().map(|_| Sha256::new());
    let mut copied = 0u64;

    loop {
        let read = source.read(buffer)?;
        if read == 0 {
            break;
        }

        if copied + read as u64 > chunk.size {
            bail!(
                "{name} grew past the {} bytes the manifest records while it was being read.",
                chunk.size
            );
        }

        let bytes = &mut buffer[..read];
        hash.update(&*bytes);
        if let Some(cipher) = &cipher {
            cipher.apply(bytes, copied);
        }
        if let Some(plain) = plain.as_mut() {
            plain.update(&*bytes);
        }
        write_exactly(out, bytes, offset + copied)?;
        copied += read as u64;
        progress.advance(read as u64);
    }

    if copied != chunk.size {
        bail!(
            "{name} has {copied} bytes, the manifest records {} bytes.",
            chunk.size
        );
    }

    if !chunk.sha256_matches(&hex::encode(hash.finalize())) {
        bail!(
            "{name} does not match the sha256 the manifest records for chunk {}/{count}. It is damaged or belongs to \
             another backup — download it again.",
            chunk.i + 1
        );
    }

    if let Some(plain) = plain
        && Some(hex::encode(plain.finalize()).as_str()) != plain_sha256
    {
        bail!(
            "{name} matched its encrypted sha256 but decrypted to bytes that do not match the manifest for chunk \
             {}/{count}. That points at telstore rather than at the download.",
            chunk.i + 1
        );
    }

    Ok(())
}

pub async fn run_join(manifest: &str, options: &Options, deps: &Deps) -> Result<()> {
    let cwd = std::env::current_dir()?;
    run_join_in(manifest, options, &cwd, deps).await.map(|_| ())
}

/// `run_join` against a working directory of the caller's choosing; returns the file written.
pub async fn run_join_in(
    manifest_path: &str,
    options: &Options,
    cwd: &Path,
    deps: &Deps,
) -> Result<PathBuf> {
    let warn = deps.write_err.clone();

    let absolute = resolve_path(cwd, Path::new(manifest_path));
    let manifest = read_manifest(manifest_path, &absolute)?;
    let id = assert_plain_id(manifest.id_value())?;

    let dir_path = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let dir = dir_path.to_string_lossy().into_owned();
    let files: Vec<PathBuf> = manifest
        .chunks
        .iter()
        .map(|chunk| dir_path.join(chunk_file_name(&id, chunk.i)))
        .collect();

    check_chunk_files(&manifest, &id, &files, &dir)?;

    // After the cheap presence check and before the overwrite question, for restore's reason.
    let opened: Option<Opened> = if manifest.is_encrypted() {
        let say = |line: &str| deps.log(line);
        let unlock = UnlockOptions {
            ask: &*deps.read_secret,
            interactive: deps.interactive,
            say: &say,
        };
        Some(unlock_manifest(&manifest, &unlock, &mut Vec::new())?.opened)
    } else {
        None
    };

    let target = match &options.out {
        Some(out) => resolve_path(cwd, Path::new(out)),
        None => resolve_path(cwd, Path::new(&safe_out_name(manifest.name_value())?)),
    };
    let target_text = target.to_string_lossy().into_owned();

    // Not `.partial`: that name is restore's, and truncating it would throw away a download.
    let joining = PathBuf::from(format!("{target_text}.joining"));

    if exists(&target)?
        && !(deps.confirm)(&format!("{target_text} already exists. Overwrite? [y/N] "))?
    {
        bail!("Cancelled on request.");
    }

    deps.log(&format!("Backup {}", manifest.id()));
    if opened.is_some() {
        deps.log("Lock   encrypted");
    }
    deps.log(&format!(
        "File   {target_text} ({}, {} chunks)",
        bytes(manifest.size),
        manifest.chunks.len()
    ));
    deps.log(&format!("From   {dir}\n"));

    // Said before the open, so a Ctrl-C between the two still has the name to remove.
    interrupt::set_temp_chunk(Some(joining.clone()));

    let result = (|| -> Result<()> {
        let out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&joining)?;
        let mut buffer = vec![0u8; COPY_SIZE];
        let count = manifest.chunks.len();
        let progress = Progress::new(manifest.size, 0, &format!("Chunk 1/{count}"), warn.clone());

        let copied = (|| -> Result<()> {
            for (chunk, file) in manifest.chunks.iter().zip(&files) {
                progress.set_label(&format!("Chunk {}/{count}", chunk.i + 1));
                let cipher = match &opened {
                    Some(opened) => Some(ChunkCipher::new(
                        &opened.keys.chunk_key,
                        chunk.iv.as_deref().unwrap_or_default(),
                    )?),
                    None => None,
                };
                copy_chunk(Copy {
                    file,
                    out: &out,
                    offset: chunk.i * manifest.chunk_size,
                    chunk,
                    count,
                    buffer: &mut buffer,
                    progress: &progress,
                    cipher,
                    plain_sha256: opened
                        .as_ref()
                        .and_then(|o| o.plain_sha256.get(chunk.i as usize))
                        .map(String::as_str),
                })?;
            }
            Ok(())
        })();
        progress.finish();
        copied?;
        drop(out);

        // Every chunk matched and the length is still wrong means the layout went wrong.
        let written = std::fs::metadata(&joining)?.len();
        if written != manifest.size {
            bail!(
                "The joined file has {written} bytes, the manifest records {} bytes — mismatch.",
                manifest.size
            );
        }

        std::fs::rename(&joining, &target)?;
        Ok(())
    })();

    if let Err(err) = result {
        // Nothing worth keeping, unlike restore's .partial: the chunks are still on disk.
        match std::fs::remove_file(&joining) {
            Ok(()) => {}
            Err(rm) if rm.kind() == std::io::ErrorKind::NotFound => {}
            Err(rm) => warn(&format!(
                "\nCould not remove {} ({rm}). It is incomplete — remove it by hand.\n",
                joining.display()
            )),
        }
        interrupt::set_temp_chunk(None);
        return Err(err);
    }

    interrupt::set_temp_chunk(None);

    deps.log(&format!(
        "\nDone. Wrote {} to {target_text}",
        bytes(manifest.size)
    ));

    Ok(target)
}
