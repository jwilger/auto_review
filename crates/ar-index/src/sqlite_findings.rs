//! Persistent review runs and per-comment state.
use crate::findings::{
    Evaluation, EvaluationSource, Feedback, Finding, FindingKey, FindingPr, FindingStore,
    ReviewRun, StoredFinding,
};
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
CREATE TABLE IF NOT EXISTS judgment_slots (
    finding_id TEXT NOT NULL, review_id INTEGER NOT NULL, final_head_sha TEXT NOT NULL,
    provider TEXT NOT NULL, owner TEXT NOT NULL, repo TEXT NOT NULL, pr_number INTEGER NOT NULL,
    outcome TEXT, reason TEXT, judged_at INTEGER,
    PRIMARY KEY(finding_id, review_id, final_head_sha),
    FOREIGN KEY(finding_id, review_id) REFERENCES review_findings(finding_id, review_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS slots_pr ON judgment_slots(provider, owner, repo, pr_number);
CREATE TABLE IF NOT EXISTS finding_feedback (
    id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, finding_id TEXT NOT NULL,
    review_id INTEGER NOT NULL, verb TEXT NOT NULL, actor_login TEXT NOT NULL,
    actor_is_author INTEGER NOT NULL, source_comment_id INTEGER NOT NULL,
    reason TEXT, created_at INTEGER NOT NULL,
    UNIQUE(finding_id, review_id, actor_login, verb),
    FOREIGN KEY(finding_id, review_id) REFERENCES review_findings(finding_id, review_id) ON DELETE CASCADE
);

CREATE TRIGGER IF NOT EXISTS apply_feedback AFTER INSERT ON finding_feedback
BEGIN
  UPDATE review_findings SET
    outcome = CASE NEW.verb WHEN 'addressed' THEN 'addressed'
                            WHEN 'incorrect' THEN 'dismissed_incorrect'
                            WHEN 'wontfix' THEN 'dismissed_wont_fix' END,
    outcome_source = 'feedback', outcome_at = NEW.created_at, outcome_reason = NEW.reason
  WHERE finding_id = NEW.finding_id AND review_id = NEW.review_id
    AND NEW.id = (SELECT id FROM finding_feedback
      WHERE finding_id = NEW.finding_id AND review_id = NEW.review_id
      ORDER BY actor_is_author DESC, created_at DESC, id DESC LIMIT 1);
END;";

/// Private SQLite database, with the same constraints as persistent storage.
pub struct InMemoryFindingStore {
    /// Kept alive for this store's lifetime.
    pool: SqlitePool,
}

/// Durable findings in an independent SQLite file.
pub struct SqliteFindingStore {
    /// SQLite enforces cascading retention on every connection.
    pool: SqlitePool,
}

/// A single implementation keeps retention and feedback rules identical.
trait Database: Send + Sync {
    /// Connection to this store.
    fn pool(&self) -> &SqlitePool;
}

impl Database for InMemoryFindingStore {
    fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

impl Database for SqliteFindingStore {
    fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

impl InMemoryFindingStore {
    /// Create a fresh, isolated database.
    ///
    /// # Errors
    ///
    /// Returns any connection or schema error.
    #[inline]
    pub async fn new() -> Result<Self, sqlx::Error> {
        Ok(Self {
            pool: connect(SqliteConnectOptions::new().in_memory(true)).await?,
        })
    }
}

impl SqliteFindingStore {
    /// Count the runs a purge would delete, excluding runs exactly at the cutoff.
    ///
    /// # Errors
    ///
    /// Returns any database error when counting expired runs.
    #[inline]
    pub async fn count_older_than(path: &Path, cutoff: i64) -> Result<i64, sqlx::Error> {
        let options = SqliteConnectOptions::new().filename(path).read_only(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::query_scalar("SELECT COUNT(*) FROM review_runs WHERE posted_at < ?")
            .bind(cutoff)
            .fetch_one(&pool)
            .await
    }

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
        Ok(Self {
            pool: connect(options).await?,
        })
    }
}

#[async_trait]
impl<T: Database> FindingStore for T {
    #[inline]
    async fn begin_evaluation(
        &self,
        pr: &FindingPr,
        head: &str,
        state: &str,
    ) -> Result<Vec<StoredFinding>, sqlx::Error> {
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        // A delayed unmerged close cannot undo a merge. Restore its observation
        // for every sibling, even when a legacy evaluation only wrote one row.
        let merged_head: Option<String> = if state == "closed" {
            sqlx::query_scalar(
                "SELECT CASE WHEN observed_state='merged' THEN observed_head ELSE final_head_sha END
                 FROM review_findings WHERE provider=? AND owner=? AND repo=? AND pr_number=?
                 AND (observed_state='merged' OR pr_state_at_eval='merged')
                 ORDER BY (observed_state IS 'merged') DESC, outcome_at DESC LIMIT 1",
            )
            .bind(&pr.provider)
            .bind(&pr.owner)
            .bind(&pr.repo)
            .bind(sql_id(pr.pr_number)?)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        let (current_head, current_state) = merged_head
            .as_deref()
            .map_or((head, state), |sha| (sha, "merged"));
        // Keep one observation per retained finding. Do not change the
        // recorded state of an older head until its replacement commits.
        sqlx::query(
            "UPDATE review_findings SET observed_head=?, observed_state=?,
                pr_state_at_eval=CASE WHEN final_head_sha=? THEN ? ELSE pr_state_at_eval END
             WHERE provider=? AND owner=? AND repo=? AND pr_number=?
             AND outcome_source IS NOT 'feedback'
             AND (observed_head IS NOT ? OR observed_state IS NOT ?
                  OR (final_head_sha=? AND pr_state_at_eval IS NOT ?))",
        )
        .bind(current_head)
        .bind(current_state)
        .bind(current_head)
        .bind(current_state)
        .bind(&pr.provider)
        .bind(&pr.owner)
        .bind(&pr.repo)
        .bind(sql_id(pr.pr_number)?)
        .bind(current_head)
        .bind(current_state)
        .bind(current_head)
        .bind(current_state)
        .execute(&mut *tx)
        .await?;
        let rows = sqlx::query_as(
            "SELECT * FROM review_findings WHERE provider=? AND owner=? AND repo=?
             AND pr_number=? ORDER BY posted_at, rowid",
        )
        .bind(&pr.provider)
        .bind(&pr.owner)
        .bind(&pr.repo)
        .bind(sql_id(pr.pr_number)?)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    #[inline]
    async fn findings_for_pr(&self, pr: &FindingPr) -> Result<Vec<StoredFinding>, sqlx::Error> {
        sqlx::query_as(
            "SELECT * FROM review_findings WHERE provider=? AND owner=? AND repo=?
             AND pr_number=? ORDER BY posted_at, rowid",
        )
        .bind(&pr.provider)
        .bind(&pr.owner)
        .bind(&pr.repo)
        .bind(sql_id(pr.pr_number)?)
        .fetch_all(self.pool())
        .await
    }

    #[inline]
    async fn purge_older_than(&self, cutoff: i64) -> Result<u64, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM review_runs WHERE posted_at < ?")
            .bind(cutoff)
            .execute(self.pool())
            .await?
            .rows_affected())
    }

    #[inline]
    async fn record_feedback(
        &self,
        key: &FindingKey,
        feedback: &Feedback,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "INSERT INTO finding_feedback(provider,finding_id,review_id,verb,actor_login,
            actor_is_author,source_comment_id,reason,created_at)
            SELECT provider,finding_id,review_id,?,?,?,?,?,? FROM review_findings
            WHERE finding_id=? AND review_id=?
            ON CONFLICT(finding_id,review_id,actor_login,verb) DO NOTHING",
        )
        .bind(feedback.verb)
        .bind(&feedback.actor_login)
        .bind(feedback.actor_is_author)
        .bind(sql_id(feedback.source_comment_id)?)
        .bind(&feedback.reason)
        .bind(feedback.created_at)
        .bind(&key.finding_id)
        .bind(sql_id(key.review_id)?)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    #[inline]
    async fn record_findings(
        &self,
        run: &ReviewRun,
        findings: &[Finding],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "INSERT INTO review_runs(provider,owner,repo,pr_number,review_id,head_sha,posted_at,
            incremental,findings_posted,errors,warnings,notes,verifier_dropped,cost_usd)
            VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(provider,owner,repo,pr_number,review_id) DO NOTHING",
        )
        .bind(&run.pr.provider)
        .bind(&run.pr.owner)
        .bind(&run.pr.repo)
        .bind(sql_id(run.pr.pr_number)?)
        .bind(sql_id(run.review_id)?)
        .bind(&run.head_sha)
        .bind(run.posted_at)
        .bind(run.incremental)
        .bind(run.findings_posted)
        .bind(run.errors)
        .bind(run.warnings)
        .bind(run.notes)
        .bind(run.verifier_dropped)
        .bind(run.cost_usd)
        .execute(&mut *tx)
        .await?;
        for finding in findings {
            sqlx::query(
                "INSERT INTO review_findings(provider,owner,repo,pr_number,review_id,head_sha,posted_at,
                finding_id,fp_anchor,fp_text,path,line_start,line_end,severity,category,title,message_excerpt,coordinate_version)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,1) ON CONFLICT(finding_id,review_id) DO NOTHING",
            )
            .bind(&run.pr.provider)
            .bind(&run.pr.owner)
            .bind(&run.pr.repo)
            .bind(sql_id(run.pr.pr_number)?)
            .bind(sql_id(run.review_id)?)
            .bind(&run.head_sha)
            .bind(run.posted_at)
            .bind(&finding.finding_id)
            .bind(&finding.fp_anchor)
            .bind(&finding.fp_text)
            .bind(&finding.path)
            .bind(finding.line_start)
            .bind(finding.line_end)
            .bind(&finding.severity)
            .bind(&finding.category)
            .bind(&finding.title)
            .bind(&finding.message_excerpt)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    #[inline]
    async fn recorded_judgment_slots(&self, pr: &FindingPr) -> Result<usize, sqlx::Error> {
        let spent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM judgment_slots WHERE provider=? AND owner=? AND repo=?
             AND pr_number=?",
        )
        .bind(&pr.provider)
        .bind(&pr.owner)
        .bind(&pr.repo)
        .bind(sql_id(pr.pr_number)?)
        .fetch_one(self.pool())
        .await?;
        Ok(usize::try_from(spent).unwrap_or(usize::MAX))
    }

    #[inline]
    async fn reserve_judgment(
        &self,
        key: &FindingKey,
        final_head_sha: &str,
        limit: usize,
    ) -> Result<bool, sqlx::Error> {
        // One SQLite write serializes competing evaluators without holding
        // a database transaction open across the provider call.
        Ok(sqlx::query(
            "INSERT INTO judgment_slots
             (finding_id, review_id, final_head_sha, provider, owner, repo, pr_number)
             SELECT finding_id, review_id, ?, provider, owner, repo, pr_number
             FROM review_findings f
             WHERE finding_id=? AND review_id=? AND outcome_source IS NOT 'feedback'
               AND observed_head=?
               AND (SELECT count(*) FROM judgment_slots s
                    WHERE s.provider=f.provider AND s.owner=f.owner
                      AND s.repo=f.repo AND s.pr_number=f.pr_number) < ?
             ON CONFLICT DO NOTHING",
        )
        .bind(final_head_sha)
        .bind(&key.finding_id)
        .bind(sql_id(key.review_id)?)
        .bind(final_head_sha)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .execute(self.pool())
        .await?
        .rows_affected()
            == 1)
    }

    #[inline]
    async fn set_comment_id(&self, key: &FindingKey, comment_id: u64) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE review_findings SET comment_id=? WHERE finding_id=? AND review_id=?")
            .bind(sql_id(comment_id)?)
            .bind(&key.finding_id)
            .bind(sql_id(key.review_id)?)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    #[inline]
    async fn set_outcome_if_current(
        &self,
        key: &FindingKey,
        evaluation: &Evaluation,
        observed_final_head: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool().begin().await?;
        // Cache the paid result even if the current head changed during the call.
        if matches!(evaluation.outcome_source, EvaluationSource::LlmJudge) {
            sqlx::query(
                "UPDATE judgment_slots SET outcome=?, reason=?, judged_at=?
                 WHERE finding_id=? AND review_id=? AND final_head_sha=? AND outcome IS NULL",
            )
            .bind(evaluation.outcome)
            .bind(&evaluation.outcome_reason)
            .bind(evaluation.outcome_at)
            .bind(&key.finding_id)
            .bind(sql_id(key.review_id)?)
            .bind(&evaluation.final_head_sha)
            .execute(&mut *tx)
            .await?;
        }
        // A returning immutable head recovers its original verdict and timestamp.
        sqlx::query(
            "WITH saved AS (
                SELECT outcome, reason, judged_at FROM judgment_slots
                WHERE finding_id=? AND review_id=? AND final_head_sha=? AND outcome IS NOT NULL
             )
             UPDATE review_findings SET
            outcome=COALESCE((SELECT outcome FROM saved), ?),
            outcome_source=CASE WHEN EXISTS(SELECT 1 FROM saved) THEN 'llm_judge' ELSE ? END,
            outcome_at=COALESCE((SELECT judged_at FROM saved), ?),
            outcome_reason=CASE WHEN EXISTS(SELECT 1 FROM saved) THEN (SELECT reason FROM saved) ELSE ? END,
            final_head_sha=?, pr_state_at_eval=CASE
                WHEN observed_head=? THEN observed_state
                WHEN final_head_sha=? AND pr_state_at_eval IS NOT NULL THEN pr_state_at_eval
                ELSE ? END
            WHERE finding_id=? AND review_id=? AND outcome_source IS NOT 'feedback'
              AND (observed_head IS NULL OR observed_head=?)
              AND (final_head_sha IS ? OR final_head_sha IS ?)
              AND (final_head_sha IS NOT ? OR
                   (outcome_source IS NOT 'llm_judge' AND
                    (? <> 'deterministic' OR ? <> 'unknown' OR
                     (outcome_source IS NOT 'skipped' AND outcome NOT IN ('pending', 'not_addressed')))))",
        )
        .bind(&key.finding_id)
        .bind(sql_id(key.review_id)?)
        .bind(&evaluation.final_head_sha)
        .bind(evaluation.outcome)
        .bind(evaluation.outcome_source)
        .bind(evaluation.outcome_at)
        .bind(&evaluation.outcome_reason)
        .bind(&evaluation.final_head_sha)
        .bind(&evaluation.final_head_sha)
        .bind(&evaluation.final_head_sha)
        .bind(&evaluation.pr_state_at_eval)
        .bind(&key.finding_id)
        .bind(sql_id(key.review_id)?)
        .bind(&evaluation.final_head_sha)
        .bind(observed_final_head)
        .bind(&evaluation.final_head_sha)
        .bind(&evaluation.final_head_sha)
        .bind(evaluation.outcome_source)
        .bind(evaluation.outcome)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
}

/// Serialize writes and keep the private in-memory database alive while idle.
async fn connect(options: SqliteConnectOptions) -> Result<SqlitePool, sqlx::Error> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(options.foreign_keys(true))
        .await?;
    sqlx::raw_sql(SCHEMA).execute(&pool).await?;
    // Serialize the version check and the schema change across openers.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let versioned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('review_findings') WHERE name='coordinate_version')",
    ).fetch_one(&mut *tx).await?;
    if !versioned {
        sqlx::query(
            "ALTER TABLE review_findings ADD COLUMN coordinate_version INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&mut *tx)
        .await?;
    }
    let observed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('review_findings') WHERE name='observed_head')",
    ).fetch_one(&mut *tx).await?;
    if !observed {
        sqlx::raw_sql(
            "ALTER TABLE review_findings ADD COLUMN observed_head TEXT;
                       ALTER TABLE review_findings ADD COLUMN observed_state TEXT;",
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(pool)
}

/// SQLite INTEGER is signed. Never alias an out-of-range host identifier.
fn sql_id(value: u64) -> Result<i64, sqlx::Error> {
    i64::try_from(value).map_err(|err| sqlx::Error::Encode(Box::new(err)))
}
