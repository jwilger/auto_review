//! Translate the published review into storage inputs.
use crate::ReviewJob;
use ar_index::findings::{Finding, FindingKey, FindingPr, FindingStore, ReviewRun};
use ar_review::{ReviewOutcome, ReviewSeverity};
use std::time::SystemTime;

/// Persist published findings independently of history and status updates.
pub async fn record(
    store: &dyn FindingStore,
    provider: &str,
    job: &ReviewJob,
    incremental: bool,
    outcome: &ReviewOutcome,
) {
    let count = |n| u32::try_from(n).unwrap_or(u32::MAX);
    let run = ReviewRun {
        pr: FindingPr {
            provider: provider.to_owned(),
            owner: job.owner.clone(),
            repo: job.repo.clone(),
            pr_number: job.pr_number,
        },
        review_id: outcome.review_id,
        head_sha: job.head_sha.clone(),
        posted_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |dur| dur.as_secs().cast_signed()),
        incremental,
        findings_posted: count(outcome.posted.len()),
        errors: count(outcome.errors),
        warnings: count(outcome.warnings),
        notes: count(outcome.notes),
        verifier_dropped: count(outcome.verifier_dropped),
        cost_usd: outcome.estimated_total_cost_usd,
    };
    let posted: Vec<_> = outcome
        .posted
        .iter()
        .map(|item| Finding {
            finding_id: item.id.clone(),
            fp_anchor: item.fp_anchor.clone(),
            fp_text: item.fp_text.clone(),
            path: item.path.clone(),
            line_start: item.line_start,
            line_end: item.line_end,
            severity: match item.severity {
                ReviewSeverity::Error => "error",
                ReviewSeverity::Warning => "warning",
                ReviewSeverity::Note => "note",
            }
            .to_owned(),
            category: item.category.as_str().to_owned(),
            title: item.title.clone(),
            message_excerpt: item.message_excerpt.clone(),
        })
        .collect();
    if let Err(err) = store.record_findings(&run, &posted).await {
        tracing::warn!(error = %err, provider, review_id = run.review_id, "failed to record review findings");
        return;
    }
    for item in &outcome.posted {
        let Some(comment_id) = item.comment_id else {
            continue;
        };
        let key = FindingKey {
            finding_id: item.id.clone(),
            review_id: run.review_id,
        };
        if let Err(err) = store.set_comment_id(&key, comment_id).await {
            tracing::warn!(error = %err, provider, review_id = run.review_id, comment_id, "failed to bind finding comment");
        }
    }
}
