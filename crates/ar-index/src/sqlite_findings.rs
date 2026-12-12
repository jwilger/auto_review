//! Persistent review runs and per-comment state.
use crate::findings::FindingStore;
use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::Path;

/// Unix timestamps are seconds. A forced review of the same head may reuse a marker.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS review_runs (
    provider TEXT NOT NULL, owner TEXT NOT NULL, repo TEXT NOT NULL, pr_number INTEGER NOT NULL,
    review_id INTEGER NOT NULL, head_sha TEXT NOT NULL, posted_at INTEGER NOT NULL,
    incremental INTEGER NOT NULL, findings_posted INTEGER NOT NULL, errors INTEGER NOT NULL,
    warnings INTEGER NOT NULL, notes INTEGER NOT NULL, verifier_dropped INTEGER NOT NULL,
    cost_usd REAL NOT NULL, PRIMARY KEY(provider, owner, repo, pr_number, review_id)
);
CREATE INDEX IF NOT EXISTS runs_posted ON review_runs(posted_at);
CREATE TABLE IF NOT EXISTS review_findings (
    finding_id TEXT NOT NULL, fp_anchor TEXT NOT NULL, fp_text TEXT NOT NULL,
    provider TEXT NOT NULL, owner TEXT NOT NULL, repo TEXT NOT NULL, pr_number INTEGER NOT NULL,
    review_id INTEGER NOT NULL, head_sha TEXT NOT NULL, path TEXT NOT NULL,
    line_start INTEGER NOT NULL, line_end INTEGER, severity TEXT NOT NULL, category TEXT NOT NULL,
    title TEXT NOT NULL, message_excerpt TEXT NOT NULL, comment_id INTEGER, posted_at INTEGER NOT NULL,
    outcome TEXT NOT NULL DEFAULT 'pending', outcome_source TEXT, outcome_reason TEXT,
    outcome_at INTEGER, final_head_sha TEXT, pr_state_at_eval TEXT,
    reactions_positive INTEGER NOT NULL DEFAULT 0, reactions_negative INTEGER NOT NULL DEFAULT 0,
    thread_resolved INTEGER,
    PRIMARY KEY(finding_id, review_id),
    FOREIGN KEY(provider, owner, repo, pr_number, review_id)
      REFERENCES review_runs(provider, owner, repo, pr_number, review_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS findings_pr ON review_findings(provider, owner, repo, pr_number);
CREATE INDEX IF NOT EXISTS findings_posted ON review_findings(posted_at);
CREATE TABLE IF NOT EXISTS finding_feedback (
    id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, finding_id TEXT NOT NULL,
    review_id INTEGER NOT NULL, verb TEXT NOT NULL, actor_login TEXT NOT NULL,
    actor_is_author INTEGER NOT NULL, source_comment_id INTEGER NOT NULL,
    reason TEXT, created_at INTEGER NOT NULL,
    UNIQUE(finding_id, review_id, actor_login, verb),
    FOREIGN KEY(finding_id, review_id) REFERENCES review_findings(finding_id, review_id) ON DELETE CASCADE
);";

/// Durable findings in an independent SQLite file.
pub struct SqliteFindingStore {
    /// SQLite enforces cascading retention on every connection.
    pool: SqlitePool,
}

impl SqliteFindingStore {
    /// Open or initialize a findings database.
    ///
    /// # Errors
    ///
    /// Returns the connection or schema error if initialization fails.
    #[inline]
    pub async fn open(path: &Path) -> Result<Self, sqlx::Error> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl FindingStore for SqliteFindingStore {
    #[inline]
    async fn purge_older_than(&self, cutoff: i64) -> Result<u64, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM review_runs WHERE posted_at < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}
