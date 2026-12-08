//! Shared path resolution helpers (`$XDG_DATA_HOME` / `$HOME` + env overrides).

use std::path::PathBuf;

use anyhow::{Context, Result};

/// Returns `$HOME`, failing with an actionable hint naming `env_hint`.
pub fn home_dir(env_hint: &str) -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("HOME is not set; set {env_hint} instead"))
}

/// Resolves `<env_var>`, else `$XDG_DATA_HOME/<app>`, else `$HOME/.local/share/<app>`.
pub fn xdg_data_dir(env_var: &str, app: &str) -> Result<PathBuf> {
    if let Some(value) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(value));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join(app));
    }
    Ok(home_dir(env_var)?.join(".local").join("share").join(app))
}
