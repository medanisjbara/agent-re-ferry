//! Content-addressed session snapshots.
//!
//! A snapshot is the reduced transcript of a native session, written at full
//! fidelity because it may become the only copy once the native session is
//! garbage-collected. Files are content-addressed under the XDG data dir; the
//! ledger keeps the index (see `ledger::Store::upsert_snapshot`).

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::transcript::{Digest, fnv1a};

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn from_env() -> Result<Self> {
        Ok(Self::at(crate::paths::xdg_data_dir(
            crate::ledger::HOME_ENV,
            "arferry",
        )?))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    /// Writes the digest and returns the file name recorded in the ledger index.
    pub fn write(&self, digest: &Digest) -> Result<String> {
        let bytes = serde_json::to_vec(digest).context("serializing snapshot")?;
        let name = format!("{:016x}.json", fnv1a(&bytes));
        let dir = self.dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(&name);
        if !path.exists() {
            std::fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(name)
    }

    pub fn read(&self, name: &str) -> Result<Digest> {
        let path = self.dir().join(name);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Runtime;
    use crate::transcript::{Event, EventKind, ReductionStats};

    fn digest(text: &str) -> Digest {
        Digest {
            runtime: Runtime::Agy,
            session_id: "agy-1".to_owned(),
            title: None,
            workspace: None,
            stats: ReductionStats::default(),
            events: vec![Event {
                id: "e1".to_owned(),
                ts: None,
                kind: EventKind::User,
                text: Some(text.to_owned()),
                tool: None,
            }],
        }
    }

    #[test]
    fn round_trips_and_is_content_addressed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        let first = store.write(&digest("hello")).expect("write");
        let second = store.write(&digest("hello")).expect("write again");
        assert_eq!(first, second, "same content, same file");
        assert!(first.ends_with(".json"));

        let other = store.write(&digest("different")).expect("write other");
        assert_ne!(first, other);

        let read = store.read(&first).expect("read");
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.events[0].text.as_deref(), Some("hello"));
    }
}
