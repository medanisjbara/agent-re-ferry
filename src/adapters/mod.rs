//! Native runtime adapters.

pub mod agy;
pub mod opencode;

use std::path::PathBuf;

use anyhow::{Context, Result};

pub(super) fn home_dir(env_hint: &str) -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("HOME is not set; set {env_hint} instead"))
}
