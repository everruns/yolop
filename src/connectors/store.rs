//! Persistent storage for connector credentials.
//!
//! Credentials live in `<config_dir>/yolop/connections.toml`, beside
//! `settings.toml`. Values are written owner-only on Unix, matching the
//! settings token policy.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;
use toml::Table;
use toml::Value as TomlValue;

/// One saved connector credential bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredConnection {
    /// Form fields submitted by the user (e.g. `api_key`).
    pub fields: BTreeMap<String, String>,
    /// Optional provider metadata returned from validation.
    pub metadata: Option<Value>,
}

/// mtime plus length of connections.toml the last time this store read it.
/// Every public read and every read-modify-write goes through the store lock,
/// which refreshes on fingerprint mismatch, so hand edits or another yolop
/// process show up on next access instead of at restart. A rewrite that keeps
/// both mtime and length identical can slip past; that is the documented
/// staleness bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    mtime: SystemTime,
    len: u64,
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = metadata.modified().ok()?;
    Some(FileFingerprint {
        mtime,
        len: metadata.len(),
    })
}

#[derive(Debug, Clone, Default)]
struct ConnectionsFile {
    connections: BTreeMap<String, StoredConnection>,
    fingerprint: Option<FileFingerprint>,
}

impl ConnectionsFile {
    fn from_table(table: &Table) -> Self {
        let mut connections = BTreeMap::new();
        for (provider, value) in table {
            let Some(entry) = value.as_table() else {
                continue;
            };
            let mut fields = BTreeMap::new();
            let mut metadata = None;
            for (key, val) in entry {
                if key == "metadata" {
                    metadata = val
                        .as_str()
                        .map(|s| Value::String(s.to_string()))
                        .or_else(|| serde_json::to_value(val).ok());
                    continue;
                }
                if let Some(text) = val.as_str() {
                    fields.insert(key.clone(), text.to_string());
                }
            }
            if !fields.is_empty() {
                connections.insert(provider.clone(), StoredConnection { fields, metadata });
            }
        }
        Self {
            connections,
            fingerprint: None,
        }
    }

    fn to_table(&self) -> Table {
        let mut root = Table::new();
        for (provider, conn) in &self.connections {
            let mut entry = Table::new();
            for (key, value) in &conn.fields {
                entry.insert(key.clone(), TomlValue::String(value.clone()));
            }
            if let Some(metadata) = &conn.metadata
                && let Ok(val) = toml::Value::try_from(metadata.clone())
            {
                entry.insert("metadata".to_string(), val);
            }
            root.insert(provider.clone(), TomlValue::Table(entry));
        }
        root
    }
}

pub fn default_connections_path() -> Option<PathBuf> {
    crate::config::default_settings_path().map(|p| {
        p.parent()
            .map(|dir| dir.join("connections.toml"))
            .unwrap_or_else(|| PathBuf::from("connections.toml"))
    })
}

fn load_from(path: &Path) -> ConnectionsFile {
    try_load_from(path).unwrap_or_default()
}

fn try_load_from(path: &Path) -> Result<ConnectionsFile> {
    // Fingerprint before reading: a read can catch a truncated mid-write
    // file, and pairing it with the finished file's fingerprint would keep
    // the store from ever reloading. See `config::load_fingerprinted`.
    let fingerprint = file_fingerprint(path);
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConnectionsFile::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let table: Table =
        toml::from_str(&text).with_context(|| format!("parse connections {}", path.display()))?;
    let mut file = ConnectionsFile::from_table(&table);
    file.fingerprint = fingerprint;
    Ok(file)
}

fn save_to(path: &Path, file: &ConnectionsFile) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("create connections dir {}", parent.display()))?;
    let toml_text = toml::to_string(&file.to_table()).context("serialize connections")?;

    let file_name = path
        .file_name()
        .with_context(|| format!("connections path has no file name: {}", path.display()))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| format!("open temp connections {}", tmp_path.display()))?;
            let mut file = file;
            file.write_all(toml_text.as_bytes())
                .with_context(|| format!("write temp connections {}", tmp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("sync temp connections {}", tmp_path.display()))?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp_path, toml_text.as_bytes())
                .with_context(|| format!("write temp connections {}", tmp_path.display()))?;
            Ok(())
        }
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

/// Stable sidecar inode: never unlink a lock file, including after a crash.
pub(crate) fn private_lock_file(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    Ok(options.open(path)?)
}

/// Nonblocking attempts preserve caller cancellation and deadlines without a
/// detached blocking task that could acquire a lease after its caller aborts.
pub(crate) async fn cancellable_lock(file: std::fs::File) -> Result<std::fs::File> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok::<_, anyhow::Error>(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("MCP OAuth credential lock timed out"))??;
    Ok(file)
}

/// Thread-safe handle to persisted connector credentials.
pub struct ConnectionStore {
    path: PathBuf,
    inner: Mutex<ConnectionsFile>,
}

impl ConnectionStore {
    /// Re-read connections.toml when it changed on disk since we last looked.
    /// Must be called with the lock held, before every read and every
    /// read-modify-write, so writers never clobber an external change they
    /// did not see.
    fn refresh_locked(&self, guard: &mut MutexGuard<ConnectionsFile>) -> Result<()> {
        let fingerprint = file_fingerprint(&self.path);
        if fingerprint == guard.fingerprint {
            return Ok(());
        }
        let fresh = try_load_from(&self.path)?;
        guard.connections = fresh.connections;
        guard.fingerprint = fresh.fingerprint;
        Ok(())
    }

    /// Lock the state and refresh it from disk for a read. A failed refresh
    /// leaves the last known-good state available.
    fn lock_fresh(&self) -> MutexGuard<'_, ConnectionsFile> {
        let mut guard = self.inner.lock().expect("connections lock poisoned");
        let _ = self.refresh_locked(&mut guard);
        guard
    }

    /// Persist the map and record the new fingerprint so our own write does
    /// not look like an external change on next access.
    fn persist_locked(&self, guard: &mut MutexGuard<ConnectionsFile>) -> Result<()> {
        save_to(&self.path, &*guard)?;
        guard.fingerprint = file_fingerprint(&self.path);
        Ok(())
    }

    pub fn open(path: PathBuf) -> Self {
        let file = load_from(&path);
        Self {
            path,
            inner: Mutex::new(file),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, provider: &str) -> Option<StoredConnection> {
        self.lock_fresh().connections.get(provider).cloned()
    }

    pub fn is_connected(&self, provider: &str) -> bool {
        self.get(provider)
            .map(|c| c.fields.values().any(|v| !v.trim().is_empty()))
            .unwrap_or(false)
    }

    /// OAuth reads must fail closed rather than reuse cached credentials after
    /// a malformed or unreadable file replaces the last known-good snapshot.
    pub(crate) fn get_checked(&self, provider: &str) -> Result<Option<StoredConnection>> {
        Ok(try_load_from(&self.path)?
            .connections
            .get(provider)
            .cloned())
    }

    pub(crate) async fn compare_and_save(
        &self,
        provider: &str,
        expected: &StoredConnection,
        connection: StoredConnection,
    ) -> Result<bool> {
        let file = private_lock_file(&self.path.with_extension("connections-write.lock"))?;
        let _lease = cancellable_lock(file).await?;
        let mut guard = self.inner.lock().expect("connections lock poisoned");
        *guard = try_load_from(&self.path)?;
        if guard.connections.get(provider) != Some(expected) {
            return Ok(false);
        }
        guard.connections.insert(provider.to_string(), connection);
        self.persist_locked(&mut guard)?;
        Ok(true)
    }

    fn write_lock(&self) -> Result<std::fs::File> {
        let file = private_lock_file(&self.path.with_extension("connections-write.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn save(&self, provider: &str, connection: StoredConnection) -> Result<()> {
        let _lease = self.write_lock()?;
        let mut guard = self.inner.lock().expect("connections lock poisoned");
        *guard = try_load_from(&self.path)?;
        guard.connections.insert(provider.to_string(), connection);
        self.persist_locked(&mut guard)
    }

    pub fn clear(&self, provider: &str) -> Result<bool> {
        let _lease = self.write_lock()?;
        let mut guard = self.inner.lock().expect("connections lock poisoned");
        *guard = try_load_from(&self.path)?;
        let existed = guard.connections.remove(provider).is_some();
        self.persist_locked(&mut guard)?;
        Ok(existed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("connections.toml");
        let store = ConnectionStore::open(path.clone());

        let mut fields = BTreeMap::new();
        fields.insert("api_key".to_string(), "daytona-secret".to_string());
        store
            .save(
                "daytona",
                StoredConnection {
                    fields,
                    metadata: None,
                },
            )
            .expect("save");

        let reloaded = ConnectionStore::open(path);
        let conn = reloaded.get("daytona").expect("daytona");
        assert_eq!(
            conn.fields.get("api_key").map(String::as_str),
            Some("daytona-secret")
        );
    }

    #[test]
    fn clear_removes_provider() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = ConnectionStore::open(tmp.path().join("connections.toml"));
        store
            .save(
                "daytona",
                StoredConnection {
                    fields: BTreeMap::from([("api_key".to_string(), "x".to_string())]),
                    metadata: None,
                },
            )
            .expect("save");
        assert!(store.clear("daytona").expect("clear"));
        assert!(!store.is_connected("daytona"));
    }

    fn entry(key: &str) -> StoredConnection {
        StoredConnection {
            fields: BTreeMap::from([("key".to_string(), key.to_string())]),
            metadata: None,
        }
    }

    #[test]
    fn hot_reload_picks_up_external_connection() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("connections.toml");
        let first = ConnectionStore::open(path.clone());
        let second = ConnectionStore::open(path.clone());
        second.save("openai", entry("second")).expect("save");
        assert_eq!(
            first.get("openai").map(|c| c.fields["key"].clone()),
            Some("second".to_string())
        );
    }

    #[test]
    fn malformed_hot_reload_retains_connections_and_blocks_writes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("connections.toml");
        let store = ConnectionStore::open(path.clone());
        store.save("openai", entry("first")).expect("seed");

        std::fs::write(&path, "this = is = not = toml").expect("write malformed connections");

        assert_eq!(
            store
                .get("openai")
                .map(|connection| connection.fields["key"].clone()),
            Some("first".to_string())
        );
        assert!(store.save("github", entry("second")).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read malformed connections"),
            "this = is = not = toml"
        );
    }

    #[test]
    fn concurrent_saves_preserve_both_connections() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("connections.toml");
        let first = ConnectionStore::open(path.clone());
        let second = ConnectionStore::open(path.clone());
        first.save("openai", entry("first")).expect("save");
        // The second writer opened before the first save; read-before-write
        // must reload the first writer's entry instead of clobbering it.
        second.save("github", entry("second")).expect("save");
        let reloaded = ConnectionStore::open(path);
        assert!(reloaded.is_connected("openai"));
        assert!(reloaded.is_connected("github"));
    }
}
