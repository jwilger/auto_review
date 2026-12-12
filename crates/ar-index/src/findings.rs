//! State for posted findings, separate from incremental review history.
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// State shared by review dispatch and operator maintenance.
#[async_trait]
pub trait FindingStore: Send + Sync {
    /// Remove runs and their findings and feedback strictly before the Unix cutoff.
    async fn purge_older_than(&self, cutoff: i64) -> Result<u64, sqlx::Error>;
}

/// Use a sibling of the history database unless explicitly configured.
/// An ephemeral history has no directory, so inherit its opt-out.
#[inline]
#[must_use = "select the same backing for dispatch and purge"]
pub fn resolve_findings_path(history: &Path, configured: Option<&str>) -> Option<PathBuf> {
    let path = match configured.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None if history == Path::new(":memory:") => return None,
        None => history.with_file_name("findings.db"),
    };
    (path != Path::new(":memory:")).then_some(path)
}
