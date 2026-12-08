//! Bounded reads of the small host-owned JSONL files a session folder keeps
//! beside its SQLite authority (host diagnostics, checkpoint timeline, restore
//! intent).

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

// Matches the SQLite authority's maximum event envelope.
const MAX_RECORD_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILE_BYTES: usize = everruns_core::host::events::MAX_JSONL_RECOVERY_BYTES;
const MAX_RECORDS: usize = everruns_core::host::events::MAX_JSONL_RECOVERY_EVENTS;

/// Read every record of `path`, or nothing when it does not exist. The file
/// must be a regular, singly linked file within the authority's recovery
/// limits; blank lines are skipped and any other undecodable line fails.
pub(crate) fn read_records<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let Some(file) = open_regular(path)? else {
        return Ok(Vec::new());
    };
    if file.metadata()?.len() > MAX_FILE_BYTES as u64 {
        bail!("{} exceeds the recovery byte limit", path.display());
    }
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut line = Vec::new();
    let mut length = 0u64;
    let mut number = 0usize;
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(MAX_RECORD_BYTES as u64 + 2)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        number += 1;
        if line.len() - usize::from(line.ends_with(b"\n")) > MAX_RECORD_BYTES {
            bail!("{} line {number} exceeds the size limit", path.display());
        }
        length += line.len() as u64;
        if length > MAX_FILE_BYTES as u64 {
            bail!("{} exceeds the recovery byte limit", path.display());
        }
        if !line.iter().all(u8::is_ascii_whitespace) {
            if records.len() >= MAX_RECORDS {
                bail!("{} exceeds the recovery record limit", path.display());
            }
            records.push(
                serde_json::from_slice(&line)
                    .with_context(|| format!("parse {} line {number}", path.display()))?,
            );
        }
    }
    Ok(records)
}

fn open_regular(path: &Path) -> Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("{} must be a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            bail!("{} must have one hard link", path.display());
        }
    }
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_reads_as_empty_and_blank_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.jsonl");
        assert!(read_records::<serde_json::Value>(&path).unwrap().is_empty());
        std::fs::write(&path, "{\"a\":1}\n\n{\"a\":2}\n").unwrap();
        let records: Vec<serde_json::Value> = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
    }

    #[test]
    fn undecodable_line_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.jsonl");
        std::fs::write(&path, "{\"a\":1}\nnot json\n").unwrap();
        assert!(read_records::<serde_json::Value>(&path).is_err());
    }

    #[test]
    fn non_regular_or_linked_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_records::<serde_json::Value>(dir.path()).is_err());
        let path = dir.path().join("records.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::hard_link(&path, dir.path().join("second.jsonl")).unwrap();
            assert!(read_records::<serde_json::Value>(&path).is_err());
        }
    }

    #[test]
    fn oversized_line_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.jsonl");
        let line = format!("\"{}\"\n", "x".repeat(MAX_RECORD_BYTES + 1));
        std::fs::write(&path, line).unwrap();
        assert!(read_records::<serde_json::Value>(&path).is_err());
    }
}
