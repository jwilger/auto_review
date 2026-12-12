//! Finding outcome evaluation with optional Cheap-tier judgment.
use alloc::collections::BTreeMap;
use ar_forge::{PathEvidence, ReviewHost};
use ar_index::findings::{
    Evaluation, EvaluationSource, FindingKey, FindingPr, FindingStore, StoredFinding, Verdict,
};
use ar_review::addressed::{
    compare_for_judgment, judge_addressed, region_touched, FileHunks, JudgeItem, Region,
    Verdict as Judgment, BATCH_SIZE, DEFAULT_CONTEXT,
};
use ar_review::ReviewSeverity;
use core::mem;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

/// Closed set of finding states reported by a close evaluation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FindingOutcome {
    Addressed,
    ClosedUnmerged,
    DismissedIncorrect,
    DismissedWontFix,
    NotAddressed,
    Pending,
    Unknown,
}

/// Result of one PR evaluation, independent of individual verdicts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EvaluationResult {
    Failed,
    Ok,
}

/// No repository identifiers or free text cross this boundary.
pub trait OutcomeObserver: Send + Sync {
    /// Count a completed evaluation or a failure, including a worker timeout.
    fn evaluation(&self, result: EvaluationResult);
    /// Report a reconciled finding once per successful evaluation.
    fn finding(&self, outcome: FindingOutcome, severity: ReviewSeverity);
    /// Count a judge batch before awaiting the provider.
    fn judge_call(&self);
}

/// A reserved batch is persisted before collecting the next one.
#[derive(Default)]
struct Batch {
    /// Evidence in provider order.
    items: Vec<JudgeItem>,
    /// Corresponding keys and observed heads for conditional writes.
    targets: Vec<(FindingKey, Option<String>)>,
}

impl Batch {
    /// Commit each completed provider response, including unknown decisions.
    async fn flush(
        &mut self,
        judge: &OutcomeJudge<'_>,
        store: &dyn FindingStore,
        final_head_sha: &str,
        pr_state: &str,
        outcome_at: i64,
    ) -> Result<(), EvaluationError> {
        if let Some(observer) = judge.observer {
            observer.judge_call();
        }
        let decisions = judge_addressed(judge.llm, &self.items).await;
        self.items.clear();
        store_judgments(
            store,
            final_head_sha,
            pr_state,
            outcome_at,
            mem::take(&mut self.targets),
            decisions,
        )
        .await
    }
}

/// A diff without an independent inventory may end at a file boundary.
/// An opaque embedded binary stream may likewise conceal later changes.
#[derive(Default)]
struct Comparison {
    /// Changes positively identified in the diff.
    files: HashMap<String, FileHunks>,
    /// Positive identity evidence even when the diff might be partial.
    path_evidence: HashMap<String, PathEvidence>,
    /// A comparison can identify edits without proving their absence.
    unverified: bool,
    /// Valid rendering with matching edit totals when inventory is available.
    valid_patch: bool,
}

impl Comparison {
    /// Require independent evidence of a change even when a rendered hunk overlaps.
    fn verified_file(&self, path: &str) -> Option<&FileHunks> {
        if self.valid_patch
            && matches!(
                self.path_evidence.get(path),
                Some(PathEvidence::Changed | PathEvidence::WholeFile)
            )
        {
            self.files.get(path)
        } else {
            None
        }
    }
}

/// Store and reconciliation failures, distinct from a failed host comparison.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EvaluationError {
    /// Another evaluation or a new review invalidated the original snapshot.
    #[error("final head conflict: refresh the pull request before retrying")]
    HeadConflict,
    /// The store could not read or update a finding.
    #[error(transparent)]
    Store(#[from] sqlx::Error),
}

/// Cheap-tier evaluator with one allowance across all reviewed heads.
pub struct OutcomeJudge<'llm> {
    /// Maximum judgments per pull request across retained findings.
    limit: usize,
    /// Shared router, including provider concurrency limits.
    llm: &'llm ar_llm::Router,
    /// Optional close-event telemetry.
    observer: Option<&'llm dyn OutcomeObserver>,
}

impl<'llm> OutcomeJudge<'llm> {
    /// Evaluate all findings, including the touched regions.
    ///
    /// # Errors
    /// Returns storage errors and head conflicts as in [`evaluate_pr_outcomes`].
    #[inline]
    pub async fn evaluate_pr_outcomes(
        &self,
        host: &dyn ReviewHost,
        store: &dyn FindingStore,
        key: &FindingPr,
        final_head_sha: &str,
        pr_state: &str,
    ) -> Result<(), EvaluationError> {
        let result = evaluate(host, store, key, final_head_sha, pr_state, Some(self)).await;
        if let Some(observer) = self.observer {
            observer.evaluation(if result.is_ok() {
                EvaluationResult::Ok
            } else {
                EvaluationResult::Failed
            });
        }
        result
    }
    /// Build an evaluator with an explicit PR budget. Zero disables calls.
    #[inline]
    #[must_use = "the judge runs only when evaluated"]
    pub const fn new(llm: &'llm ar_llm::Router, limit: usize) -> Self {
        Self {
            limit,
            llm,
            observer: None,
        }
    }

    /// Observe close events without counting offline backfills.
    #[inline]
    #[must_use = "use the configured judge"]
    pub const fn with_observer(mut self, observer: &'llm dyn OutcomeObserver) -> Self {
        self.observer = Some(observer);
        self
    }
}

/// Decide which findings still need judgment. A failed compare provides no
/// evidence about a finding, including whether its file still exists.
fn classify(files: Option<&Comparison>, row: &StoredFinding) -> Verdict {
    let Some(changes) = files else {
        return Verdict::Unknown;
    };
    let untouched = if changes.unverified {
        Verdict::Unknown
    } else {
        Verdict::NotAddressed
    };
    let finding = &row.finding;
    let evidence = changes.path_evidence.get(&finding.path).copied();
    if evidence == Some(PathEvidence::WholeFile)
        || (evidence == Some(PathEvidence::Changed)
            && (finding.line_start == 0 || row.coordinate_version != 1))
    {
        return Verdict::Pending;
    }
    let Some(file) = changes.files.get(&finding.path) else {
        return if evidence == Some(PathEvidence::Unchanged) {
            Verdict::NotAddressed
        } else {
            untouched
        };
    };
    if row.coordinate_version != 1 {
        return Verdict::Pending;
    }
    match region_touched(file, finding.line_start, finding.line_end, DEFAULT_CONTEXT) {
        Region::Untouched => untouched,
        Region::Touched | Region::FileDeleted => Verdict::Pending,
    }
}

/// Compare each posted revision once, including findings from repeated reviews.
/// Leave touched or deleted regions pending for judgment. Preserve feedback
/// and completed judgments for this head when replaying the evaluation.
///
/// This is the deterministic library stage (MEAS-07). The judge (MEAS-08)
/// consumes pending rows before gateway close events (MEAS-09) use both.
///
/// # Errors
/// Returns a store error or a head conflict. Refresh the authoritative
/// pull request before retrying after a conflict or partial writes.
#[inline]
#[expect(
    clippy::module_name_repetitions,
    reason = "public evaluator name specified in issue 56"
)]
pub async fn evaluate_pr_outcomes(
    host: &dyn ReviewHost,
    store: &dyn FindingStore,
    key: &FindingPr,
    final_head_sha: &str,
    pr_state: &str,
) -> Result<(), EvaluationError> {
    evaluate(host, store, key, final_head_sha, pr_state, None).await
}

/// Group eligible rows so each posted head needs just one comparison.
fn group_by_head(
    rows: Vec<StoredFinding>,
    final_head_sha: &str,
) -> BTreeMap<String, Vec<StoredFinding>> {
    let mut groups = BTreeMap::<String, Vec<StoredFinding>>::new();
    for row in rows {
        if row.outcome_source.as_deref() == Some("feedback") {
            continue;
        }
        if row.outcome_source.as_deref() == Some("llm_judge")
            && row.final_head_sha.as_deref() == Some(final_head_sha)
        {
            continue;
        }
        groups.entry(row.head_sha.clone()).or_default().push(row);
    }
    groups
}

/// Reject an unmerged close that conflicts with an already recorded merge.
fn check_close(
    snapshot: &[StoredFinding],
    final_head_sha: &str,
    pr_state: &str,
) -> Result<(), EvaluationError> {
    // A merged PR cannot be reopened. Legacy rows may predate the
    // observation columns, so check persisted evaluation state as well.
    if pr_state == "closed"
        && snapshot.iter().any(|row| {
            row.pr_state_at_eval.as_deref() == Some("merged")
                && row.final_head_sha.as_deref() != Some(final_head_sha)
        })
    {
        return Err(EvaluationError::HeadConflict);
    }
    Ok(())
}

/// Collect bounded evidence across heads and retain the snapshot for conditional writes.
async fn evaluate(
    host: &dyn ReviewHost,
    store: &dyn FindingStore,
    key: &FindingPr,
    final_head_sha: &str,
    pr_state: &str,
    judge: Option<&OutcomeJudge<'_>>,
) -> Result<(), EvaluationError> {
    let snapshot = store
        .begin_evaluation(key, final_head_sha, pr_state)
        .await?;
    check_close(&snapshot, final_head_sha, pr_state)?;
    let groups = group_by_head(snapshot, final_head_sha);
    let limit = judge.map_or(0, |configured| configured.limit);
    let mut available = if limit == 0 {
        0
    } else {
        limit.saturating_sub(store.recorded_judgment_slots(key).await?)
    };
    let mut batch = Batch::default();
    let outcome_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |dur| dur.as_secs().cast_signed());
    for (posted, rows) in groups {
        let candidates = if available > 0 {
            rows.iter().map(|row| row.finding.path.as_str()).collect()
        } else {
            HashSet::new()
        };
        let files = compare(host, key, &posted, final_head_sha, &candidates).await;
        for row in rows {
            let current = classify(files.as_ref(), &row);
            let outcome = observed_outcome(current, &row, final_head_sha);
            let target = FindingKey {
                finding_id: row.finding.finding_id.clone(),
                review_id: row.review_id,
            };
            let needs_judge = judge.is_some() && matches!(outcome, Verdict::Pending);
            let unchanged_result = unchanged(&row, final_head_sha, needs_judge, outcome);
            if let Some(configured) =
                judge.filter(|_| available > 0 && matches!(current, Verdict::Pending))
            {
                if let Some(item) = files
                    .as_ref()
                    .and_then(|changes| changes.verified_file(&row.finding.path))
                    .and_then(|file| file.judge_item(row.finding))
                {
                    if store
                        .reserve_judgment(&target, final_head_sha, limit)
                        .await?
                    {
                        available = available.saturating_sub(1);
                        batch.items.push(item);
                        batch.targets.push((target, row.final_head_sha));
                        if batch.items.len() == BATCH_SIZE || available == 0 {
                            batch
                                .flush(configured, store, final_head_sha, pr_state, outcome_at)
                                .await?;
                        }
                        continue;
                    }
                }
            }
            if unchanged_result {
                continue;
            }
            store
                .set_outcome_if_current(
                    &target,
                    &Evaluation {
                        final_head_sha: final_head_sha.to_owned(),
                        outcome: if needs_judge {
                            Verdict::Unknown
                        } else {
                            outcome
                        },
                        outcome_at,
                        outcome_reason: None,
                        outcome_source: if needs_judge {
                            EvaluationSource::Skipped
                        } else {
                            EvaluationSource::Deterministic
                        },
                        pr_state_at_eval: pr_state.to_owned(),
                    },
                    row.final_head_sha.as_deref(),
                )
                .await?;
        }
    }
    if let Some(configured) = judge.filter(|_| !batch.items.is_empty()) {
        batch
            .flush(configured, store, final_head_sha, pr_state, outcome_at)
            .await?;
    }
    // A conditional no-op may mean feedback, a judgment or a conflicting
    // head. Check the entire PR in one read, including rows skipped above.
    let rows = store.findings_for_pr(key).await?;
    if rows.iter().any(|row| {
        row.outcome_source.as_deref() != Some("feedback")
            && row.final_head_sha.as_deref() != Some(final_head_sha)
    }) {
        return Err(EvaluationError::HeadConflict);
    }
    if let Some(observer) = judge.and_then(|configured| configured.observer) {
        observe(observer, &rows, pr_state);
    }
    Ok(())
}

/// Decode only known values from the final snapshot. A human dismissal
/// can replace an automated verdict even while a batch is in flight.
fn observe(observer: &dyn OutcomeObserver, rows: &[StoredFinding], state: &str) {
    for row in rows {
        let severity = match row.finding.severity.as_str() {
            "error" => ReviewSeverity::Error,
            "warning" => ReviewSeverity::Warning,
            "note" => ReviewSeverity::Note,
            _ => continue,
        };
        let outcome = match (state, row.outcome.as_str()) {
            ("closed", _) => FindingOutcome::ClosedUnmerged,
            ("merged", "addressed") => FindingOutcome::Addressed,
            ("merged", "not_addressed") => FindingOutcome::NotAddressed,
            ("merged", "dismissed_incorrect") => FindingOutcome::DismissedIncorrect,
            ("merged", "dismissed_wont_fix") => FindingOutcome::DismissedWontFix,
            ("merged", "pending") => FindingOutcome::Pending,
            _ => FindingOutcome::Unknown,
        };
        observer.finding(outcome, severity);
    }
}

/// Read comparison evidence once per posted revision.
async fn compare(
    host: &dyn ReviewHost,
    key: &FindingPr,
    posted: &str,
    final_head_sha: &str,
    candidates: &HashSet<&str>,
) -> Option<Comparison> {
    if posted == final_head_sha {
        Some(Comparison::default())
    } else {
        host.get_outcome_diff(&key.owner, &key.repo, posted, final_head_sha)
            .await
            .ok()
            .map(|diff| {
                let evidence =
                    compare_for_judgment(&diff.diff, diff.inventory.as_deref(), |path| {
                        candidates.contains(path)
                    });
                let valid_patch =
                    evidence.complete && !diff.diff.lines().any(|line| line == "GIT binary patch");
                Comparison {
                    valid_patch,
                    path_evidence: diff.path_evidence,
                    unverified: !valid_patch || diff.inventory.is_none(),
                    files: evidence.files,
                }
            })
    }
}

/// Preserve positional alignment between the model input and the conditional writes.
async fn store_judgments(
    store: &dyn FindingStore,
    final_head_sha: &str,
    pr_state: &str,
    outcome_at: i64,
    targets: Vec<(FindingKey, Option<String>)>,
    decisions: Vec<Judgment>,
) -> Result<(), EvaluationError> {
    for ((target, observed), decision) in targets.into_iter().zip(decisions) {
        let (outcome, outcome_reason) = match decision {
            Judgment::Addressed(reason) => (Verdict::Addressed, Some(reason)),
            Judgment::NotAddressed(reason) => (Verdict::NotAddressed, Some(reason)),
            Judgment::Unknown => (Verdict::Unknown, None),
        };
        store
            .set_outcome_if_current(
                &target,
                &Evaluation {
                    final_head_sha: final_head_sha.to_owned(),
                    outcome,
                    outcome_at,
                    outcome_reason,
                    outcome_source: EvaluationSource::LlmJudge,
                    pr_state_at_eval: pr_state.to_owned(),
                },
                observed.as_deref(),
            )
            .await?;
    }

    Ok(())
}

/// A transient failure cannot invalidate an earlier comparison between immutable revisions.
fn observed_outcome(observed: Verdict, row: &StoredFinding, final_head_sha: &str) -> Verdict {
    if matches!(observed, Verdict::Unknown)
        && row.final_head_sha.as_deref() == Some(final_head_sha)
        && row.outcome_source.as_deref() == Some("deterministic")
    {
        match row.outcome.as_str() {
            "pending" => Verdict::Pending,
            "not_addressed" => Verdict::NotAddressed,
            _ => Verdict::Unknown,
        }
    } else {
        observed
    }
}

/// Skip writes when a retry reaches the same deterministic result.
fn unchanged(
    row: &StoredFinding,
    final_head_sha: &str,
    needs_judge: bool,
    outcome: Verdict,
) -> bool {
    if row.final_head_sha.as_deref() != Some(final_head_sha) {
        return false;
    }
    if row.outcome_source.as_deref() == Some("skipped") {
        return matches!(outcome, Verdict::Unknown | Verdict::Pending);
    }
    if needs_judge {
        return false;
    }
    row.outcome_source.as_deref() == Some("deterministic")
        && matches!(
            (row.outcome.as_str(), outcome),
            ("unknown", Verdict::Unknown)
                | ("pending", Verdict::Pending)
                | ("not_addressed", Verdict::NotAddressed)
        )
}
