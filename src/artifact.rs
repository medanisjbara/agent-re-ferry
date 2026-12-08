//! Content-addressed handoff artifacts.
//!
//! A delivery records the exact markdown a returning agent was handed. The
//! ledger keeps the metadata; the markdown itself lives here as a plain file so
//! it can be re-read or grepped without opening sqlite.

use std::path::PathBuf;

use anyhow::{Context, Result};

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
        self.root.join("artifacts")
    }

    /// Writes the markdown under its artifact id; returns the file name.
    pub fn write(&self, artifact_id: &str, markdown: &str) -> Result<String> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let name = format!("{artifact_id}.md");
        let path = dir.join(&name);
        std::fs::write(&path, markdown).with_context(|| format!("writing {}", path.display()))?;
        Ok(name)
    }

    pub fn read(&self, file: &str) -> Result<String> {
        let path = self.dir().join(file);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_round_trip_by_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        let file = store
            .write("hf_0123456789abcdef", "# Handoff\n\nbody\n")
            .expect("write");
        assert_eq!(file, "hf_0123456789abcdef.md");
        assert_eq!(store.read(&file).expect("read"), "# Handoff\n\nbody\n");
    }
}
