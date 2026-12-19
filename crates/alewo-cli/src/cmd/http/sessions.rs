//! Recover the MCP handshake when a client presents an existing session ID.
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rmcp::transport::streamable_http_server::session::store::{
    SessionState, SessionStore, SessionStoreError,
};
use sha2::{Digest, Sha256};

use super::persistence;

const MAX_SESSION_BYTES: u64 = 64 * 1024;
const MAX_SAVED_SESSIONS: usize = 256;

#[derive(Clone)]
pub(super) struct SavedSessions {
    directory: PathBuf,
    writes: Arc<Mutex<()>>,
}

impl SavedSessions {
    pub(super) fn new(home: &Path) -> io::Result<Self> {
        let directory = home.join("mcp-sessions");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        Ok(Self {
            directory,
            writes: Arc::new(Mutex::new(())),
        })
    }

    fn path(&self, id: &str) -> PathBuf {
        // The supplied ID can come from an HTTP header and cannot be a pathname.
        let name = URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()));
        self.directory.join(format!("{name}.json"))
    }

    fn save(&self, path: &Path, state: &SessionState) -> io::Result<()> {
        let _lock = self
            .writes
            .lock()
            .map_err(|_| io::Error::other("MCP session writer failed"))?;
        persistence::write_json(path, state, MAX_SESSION_BYTES)?;
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            if stem.len() == 43
                && stem
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                && entry.file_type()?.is_file()
            {
                records.push((entry.metadata()?.modified()?, entry.path()));
            }
        }
        if records.len() > MAX_SAVED_SESSIONS {
            records.sort_unstable();
            let excess = records.len() - MAX_SAVED_SESSIONS;
            for (_, old) in records
                .into_iter()
                .filter(|(_, saved)| saved != path)
                .take(excess)
            {
                persistence::remove(&old)?;
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SessionStore for SavedSessions {
    async fn load(&self, id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        let path = self.path(id);
        Ok(
            tokio::task::spawn_blocking(move || persistence::read_json(&path, MAX_SESSION_BYTES))
                .await??,
        )
    }

    async fn store(&self, id: &str, state: &SessionState) -> Result<(), SessionStoreError> {
        let saved = self.clone();
        let path = self.path(id);
        let state = state.clone();
        tokio::task::spawn_blocking(move || saved.save(&path, &state)).await??;
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<(), SessionStoreError> {
        let path = self.path(id);
        let writes = self.writes.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = writes
                .lock()
                .map_err(|_| io::Error::other("MCP session writer failed"))?;
            persistence::remove(&path)
        })
        .await??;
        Ok(())
    }
}
