//! Session ZIP archive shared by `lm export` and `session/export`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lmcode_core::session::{SessionStore, encode_workdir_key, sessions_root};
use lmcode_llm::message::{Message, Role};
use serde_json::json;
use zip::write::SimpleFileOptions;

/// Per-file streaming copy cap when creating a session archive (64 MiB).
const MAX_ARCHIVE_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
static TEMP_ARCHIVE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write the export archive. Session files land under `session/`.
///
/// Resolves `session_dir` from `cwd` first, falling back to `SessionStore::load`
/// so cross-workdir / differently-cased / symlinked sessions export cleanly.
pub fn export_session_archive(
    cwd: &Path,
    session_id: &str,
    messages: &[Message],
    output_path: &Path,
    no_include_global_log: bool,
) -> Result<(), String> {
    lmcode_core::session::validate_session_id(session_id).map_err(|error| error.to_string())?;
    let direct = sessions_root()
        .join(encode_workdir_key(cwd))
        .join(session_id);
    let session_dir = if direct.is_dir() {
        direct
    } else if let Ok(session) = SessionStore::new().load(cwd, session_id) {
        session.directory().to_path_buf()
    } else {
        direct
    };
    export_session_archive_from_dir(
        cwd,
        &session_dir,
        session_id,
        messages,
        output_path,
        no_include_global_log,
    )
}

/// Write the export archive using an already-resolved `session_dir`.
///
/// Stages the ZIP in a temporary file outside the archive loop and skips both
/// the temp file and `output_path` so exporting into `session_dir` can never
/// recursively self-archive.
pub fn export_session_archive_from_dir(
    cwd: &Path,
    session_dir: &Path,
    session_id: &str,
    messages: &[Message],
    output_path: &Path,
    no_include_global_log: bool,
) -> Result<(), String> {
    lmcode_core::session::validate_session_id(session_id).map_err(|error| error.to_string())?;
    let session_meta = std::fs::symlink_metadata(session_dir)
        .map_err(|_| format!("session directory not found: {}", session_dir.display()))?;
    if !session_meta.file_type().is_dir() {
        return Err(format!(
            "session directory is not a regular directory: {}",
            session_dir.display()
        ));
    }
    if let Ok(out_meta) = std::fs::symlink_metadata(output_path)
        && out_meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to write archive through symlink: {}",
            output_path.display()
        ));
    }

    let now = chrono::Utc::now().to_rfc3339();
    let manifest = json!({
        "sessionId": session_id,
        "exportedAt": now,
        "lmcodeVersion": env!("CARGO_PKG_VERSION"),
        "runtime": "rust",
        "os": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        "title": messages.iter().find_map(|message| {
            if matches!(message.role, Role::User) {
                let text = message.text();
                if text.trim().is_empty() {
                    None
                } else {
                    Some(
                        text.lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(80)
                            .collect::<String>(),
                    )
                }
            } else {
                None
            }
        }),
        "workspaceDir": cwd.display().to_string(),
        "messageCount": messages.len(),
        "includesGlobalLog": !no_include_global_log,
    });

    let seq = TEMP_ARCHIVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".lmcode-export-{}-{seq}.zip.tmp", std::process::id());
    let tmp_path: PathBuf = match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(&tmp_name),
        _ => PathBuf::from(&tmp_name),
    };
    let output_canon = std::fs::canonicalize(output_path).ok();
    let write_result = (|| -> Result<(), String> {
        let file = std::fs::File::create(&tmp_path)
            .map_err(|error| format!("cannot create {}: {error}", tmp_path.display()))?;
        let tmp_canon = std::fs::canonicalize(&tmp_path).ok();
        let mut zip = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        zip.start_file("manifest.json", options)
            .map_err(|error| error.to_string())?;
        zip.write_all(
            serde_json::to_string_pretty(&manifest)
                .unwrap_or_default()
                .as_bytes(),
        )
        .map_err(|error| error.to_string())?;

        let entries = std::fs::read_dir(session_dir).map_err(|error| error.to_string())?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path == tmp_path || path == output_path {
                continue;
            }
            if let Ok(canon) = std::fs::canonicalize(&path)
                && (tmp_canon.as_ref() == Some(&canon) || output_canon.as_ref() == Some(&canon))
            {
                continue;
            }
            let is_regular_file = std::fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false);
            if !is_regular_file {
                continue;
            }
            let name = match path.file_name().and_then(|name| name.to_str()) {
                Some(name) => name,
                None => continue,
            };
            let file = std::fs::File::open(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            zip.start_file(format!("session/{name}"), options)
                .map_err(|error| error.to_string())?;
            let mut limited = file.take(MAX_ARCHIVE_ENTRY_BYTES);
            std::io::copy(&mut limited, &mut zip)
                .map_err(|error| format!("cannot archive {}: {error}", path.display()))?;
        }

        if !no_include_global_log {
            let log_path = lmcode_core::config::lmcode_home()
                .join("logs")
                .join("lmcode.log");
            let is_regular_log = std::fs::symlink_metadata(&log_path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false);
            if is_regular_log {
                let file = std::fs::File::open(&log_path)
                    .map_err(|error| format!("cannot read {}: {error}", log_path.display()))?;
                zip.start_file("logs/lmcode.log", options)
                    .map_err(|error| error.to_string())?;
                let mut limited = file.take(MAX_ARCHIVE_ENTRY_BYTES);
                std::io::copy(&mut limited, &mut zip)
                    .map_err(|error| format!("cannot archive {}: {error}", log_path.display()))?;
            }
        }

        zip.finish().map_err(|error| error.to_string())?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(windows)]
    if output_path.exists() {
        let _ = std::fs::remove_file(output_path);
    }
    if let Err(err) = std::fs::rename(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot finalize {}: {err}", output_path.display()));
    }
    Ok(())
}
