//! State for posted findings, separate from incremental review history.
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// Source of an automated verdict.
#[derive(Clone, Copy, Debug, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum EvaluationSource {
    Deterministic,
    LlmJudge,
    /// No model judgment attempted because evidence or allowance was missing.
    Skipped,
}

/// Supported feedback replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum FeedbackVerb {
    Addressed,
    Incorrect,
    Wontfix,
}

impl FeedbackVerb {
    /// Canonical chat spelling and stored value.
    #[inline]
    #[must_use = "the spelling is returned without side effects"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Addressed => "addressed",
            Self::Incorrect => "incorrect",
            Self::Wontfix => "wontfix",
        }
    }
}

/// Automated verdicts. Human dismissals require a feedback record.
#[derive(Clone, Copy, Debug, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum Verdict {
    Addressed,
    NotAddressed,
    Pending,
    Unknown,
}

/// Automatic assessment. Feedback is written separately.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct Evaluation {
    pub final_head_sha: String,
    pub outcome: Verdict,
    pub outcome_at: i64,
    pub outcome_reason: Option<String>,
    pub outcome_source: EvaluationSource,
    pub pr_state_at_eval: String,
}

/// A human reply and its provenance.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct Feedback {
    pub actor_is_author: bool,
    pub actor_login: String,
    pub created_at: i64,
    pub reason: Option<String>,
    pub source_comment_id: u64,
    pub verb: FeedbackVerb,
}

/// One inline finding as submitted, before any evaluation.
#[derive(Debug, sqlx::FromRow)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct Finding {
    pub category: String,
    pub finding_id: String,
    pub fp_anchor: String,
    pub fp_text: String,
    pub line_end: Option<u32>,
    pub line_start: u32,
    pub message_excerpt: String,
    pub path: String,
    pub severity: String,
    pub title: String,
}

/// A marker may repeat in a forced rerun of the same head.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct FindingKey {
    pub finding_id: String,
    pub review_id: u64,
}

/// Provider-scoped pull request identity.
#[derive(Debug, sqlx::FromRow)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct FindingPr {
    pub owner: String,
    pub pr_number: u64,
    pub provider: String,
    pub repo: String,
}

/// Usage and posting metadata for a single successful review.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "cross-crate callers construct the complete input by name"
)]
pub struct ReviewRun {
    pub cost_usd: f64,
    pub errors: u32,
    pub findings_posted: u32,
    pub head_sha: String,
    pub incremental: bool,
    pub notes: u32,
    pub posted_at: i64,
    pub pr: FindingPr,
    pub review_id: u64,
    pub verifier_dropped: u32,
    pub warnings: u32,
}

/// Posted identity, review context and the current evaluation.
#[derive(Debug, sqlx::FromRow)]
#[non_exhaustive]
pub struct StoredFinding {
    pub comment_id: Option<u64>,
    /// Version 1 stores posted-head coordinates. Earlier rows may use either side.
    #[sqlx(default)]
    pub coordinate_version: u32,
    pub final_head_sha: Option<String>,
    #[sqlx(flatten)]
    pub finding: Finding,
    pub head_sha: String,
    pub outcome: String,
    pub outcome_at: Option<i64>,
    pub outcome_reason: Option<String>,
    pub outcome_source: Option<String>,
    pub posted_at: i64,
    #[sqlx(flatten)]
    pub pr: FindingPr,
    pub pr_state_at_eval: Option<String>,
    pub reactions_negative: u32,
    pub reactions_positive: u32,
    pub review_id: u64,
    pub thread_resolved: Option<bool>,
}

/// State shared by review dispatch and operator maintenance.
#[async_trait]
pub trait FindingStore: Send + Sync {
    /// Register state and snapshot findings atomically before external work.
    /// A later evaluation of the same head owns its state, even if an older
    /// model response arrives last.
    async fn begin_evaluation(
        &self,
        pr: &FindingPr,
        head: &str,
        state: &str,
    ) -> Result<Vec<StoredFinding>, sqlx::Error>;
    /// Return only this provider and PR, in posting order.
    async fn findings_for_pr(&self, pr: &FindingPr) -> Result<Vec<StoredFinding>, sqlx::Error>;
    /// Remove runs and their findings and feedback strictly before the Unix cutoff.
    async fn purge_older_than(&self, cutoff: i64) -> Result<u64, sqlx::Error>;
    /// Return true only if a reply was inserted. Author replies outrank other actors.
    async fn record_feedback(
        &self,
        key: &FindingKey,
        feedback: &Feedback,
    ) -> Result<bool, sqlx::Error>;
    /// Record the run and its pending findings atomically, preserving state on retries.
    async fn record_findings(
        &self,
        run: &ReviewRun,
        findings: &[Finding],
    ) -> Result<(), sqlx::Error>;
    /// Record a run without inline findings.
    #[inline]
    async fn record_run(&self, run: &ReviewRun) -> Result<(), sqlx::Error> {
        self.record_findings(run, &[]).await
    }
    /// Count spent slots for work planning. Only a reservation authorizes a call.
    async fn recorded_judgment_slots(&self, pr: &FindingPr) -> Result<usize, sqlx::Error>;
    /// Reserve only for the latest head registered by `begin_evaluation`.
    /// A reservation survives
    /// feedback and process failure until the finding itself expires.
    async fn reserve_judgment(
        &self,
        key: &FindingKey,
        final_head_sha: &str,
        limit: usize,
    ) -> Result<bool, sqlx::Error>;
    /// Bind an inline comment to a posted marker.
    async fn set_comment_id(&self, key: &FindingKey, comment_id: u64) -> Result<(), sqlx::Error>;
    /// Set the first automatic outcome or update one on the same head.
    #[inline]
    async fn set_outcome(
        &self,
        key: &FindingKey,
        evaluation: &Evaluation,
    ) -> Result<(), sqlx::Error> {
        self.set_outcome_if_current(key, evaluation, None).await
    }
    /// Change heads only when the stored SHA is still the one observed
    /// before comparison and no other head has superseded this request.
    /// Preserve feedback and same-head judgments.
    async fn set_outcome_if_current(
        &self,
        key: &FindingKey,
        evaluation: &Evaluation,
        observed_final_head: Option<&str>,
    ) -> Result<(), sqlx::Error>;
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
