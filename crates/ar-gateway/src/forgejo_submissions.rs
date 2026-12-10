//! Durable Forgejo submitted-review inventory progress and coalescing outbox.

use alloc::collections::BTreeSet;
use ar_forge::PullReviewSummary;
use ar_orchestrator::review_history::PrKey;
use core::str::FromStr as _;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Pool, Sqlite};
use std::path::Path;

/// Never evict individual IDs: doing so would turn reviews into new work again.
const MAX_SEEN: usize = 5_000;
/// One inventory checkpoint and at most one pending wakeup per pull request.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS forgejo_review_progress (
    owner TEXT NOT NULL, repo TEXT NOT NULL, number INTEGER NOT NULL,
    seen TEXT NOT NULL, generation INTEGER NOT NULL, completed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner, repo, number)
)";

/// Storage for native submission progress, independent of the delivery UUID LRU.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct Submissions(Pool<Sqlite>);

/// The result of comparing a complete inventory with the stored checkpoint.
#[derive(Clone, Copy)]
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) enum Progress {
    /// Historical inventory cannot be attributed to this first delivery.
    Baseline,
    /// At least one newly observed review advanced the pending generation.
    New,
    /// Nothing from this actor changed the checkpoint.
    Unchanged,
}

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "group storage opening, observation, and outbox operations by lifecycle"
)]
impl Submissions {
    /// Open durable storage, or private volatile SQLite when the operator opts out.
    pub(crate) async fn open(database_path: Option<&Path>) -> anyhow::Result<Self> {
        let options = match database_path {
            Some(path) => SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
            None => SqliteConnectOptions::from_str("sqlite::memory:")?,
        };
        let mut pool_options = SqlitePoolOptions::new().max_connections(1);
        if database_path.is_none() {
            // The volatile database belongs to this connection, not the pool.
            pool_options = pool_options.idle_timeout(None).max_lifetime(None);
        }
        let pool = pool_options.connect_with(options).await?;
        sqlx::query(SCHEMA).execute(&pool).await?;
        Ok(Self(pool))
    }

    /// Atomically checkpoint new IDs and create or advance the PR's wakeup.
    pub(crate) async fn observe(
        &self,
        key: &PrKey,
        actor: &str,
        reviews: Vec<PullReviewSummary>,
    ) -> anyhow::Result<Progress> {
        let number = i64::try_from(key.pr_number)?;
        let mut transaction = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let previous: Option<(String, i64)> = sqlx::query_as(
            "SELECT seen, generation FROM forgejo_review_progress WHERE owner = ? AND repo = ? AND number = ?",
        )
        .bind(&key.owner).bind(&key.repo).bind(number)
        .fetch_optional(&mut *transaction).await?;
        let zero_generation: i64 = 0;
        let (baseline, mut seen, previous_generation) = match previous {
            Some((encoded, generation)) => (false, serde_json::from_str(&encoded)?, generation),
            None => (true, BTreeSet::new(), zero_generation),
        };
        let before = seen.len();
        seen.extend(
            reviews
                .into_iter()
                .filter(|review| {
                    review.id > 0
                        && matches!(
                            review.state.as_str(),
                            "APPROVED" | "COMMENT" | "REQUEST_CHANGES"
                        )
                        && (baseline || review.user.login.eq_ignore_ascii_case(actor))
                })
                .map(|review| review.id),
        );
        anyhow::ensure!(
            seen.len() <= MAX_SEEN,
            "Forgejo review checkpoint capacity exceeded"
        );
        if !baseline && seen.len() == before {
            transaction.commit().await?;
            return Ok(Progress::Unchanged);
        }
        let generation = if baseline {
            0
        } else {
            previous_generation
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("Forgejo review generation exhausted"))?
        };
        sqlx::query(
            "INSERT INTO forgejo_review_progress (owner, repo, number, seen, generation) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(owner, repo, number) DO UPDATE SET seen = excluded.seen, generation = excluded.generation",
        )
        .bind(&key.owner).bind(&key.repo).bind(number)
        .bind(serde_json::to_string(&seen)?).bind(generation)
        .execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(if baseline {
            Progress::Baseline
        } else {
            Progress::New
        })
    }

    /// Read a bounded batch of pending PRs for startup and saturation recovery.
    pub(crate) async fn pending(
        &self,
        after: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, PrKey)>> {
        let rows: Vec<(i64, String, String, i64)> = sqlx::query_as(
            "SELECT rowid, owner, repo, number FROM forgejo_review_progress
             WHERE rowid > ? AND generation > completed ORDER BY rowid LIMIT ?",
        )
        .bind(after)
        .bind(i64::try_from(limit)?)
        .fetch_all(&self.0)
        .await?;
        rows.into_iter()
            .map(|(rowid, owner, repo, number)| {
                Ok((
                    rowid,
                    PrKey {
                        owner,
                        pr_number: u64::try_from(number)?,
                        repo,
                    },
                ))
            })
            .collect()
    }

    /// Take the current generation without removing it from the outbox.
    pub(crate) async fn generation(&self, key: &PrKey) -> anyhow::Result<Option<i64>> {
        Ok(sqlx::query_scalar(
            "SELECT generation FROM forgejo_review_progress WHERE owner = ? AND repo = ? AND number = ? AND generation > completed",
        )
        .bind(&key.owner).bind(&key.repo).bind(i64::try_from(key.pr_number)?)
        .fetch_optional(&self.0).await?)
    }

    /// A newer observation racing with this check remains pending.
    pub(crate) async fn complete(&self, key: &PrKey, generation: i64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE forgejo_review_progress SET completed = MAX(completed, ?) WHERE owner = ? AND repo = ? AND number = ?",
        )
        .bind(generation).bind(&key.owner).bind(&key.repo).bind(i64::try_from(key.pr_number)?)
        .execute(&self.0).await?;
        Ok(())
    }
}
