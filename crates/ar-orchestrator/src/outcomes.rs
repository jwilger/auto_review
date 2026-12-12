//! Deterministic stage of finding outcome evaluation.
use alloc::collections::BTreeMap;
use ar_forge::ReviewHost;
use ar_index::findings::{
    Evaluation, EvaluationSource, FindingKey, FindingPr, FindingStore, StoredFinding, Verdict,
};
use ar_review::addressed::{compare_files, region_touched, FileHunks, Region, DEFAULT_CONTEXT};
use std::collections::HashMap;
use std::time::SystemTime;

/// A diff without an independent inventory may end at a file boundary.
/// An opaque embedded binary stream may likewise conceal later changes.
#[derive(Default)]
struct Comparison {
    /// Changes positively identified in the diff.
    files: HashMap<String, FileHunks>,
    /// A comparison can identify edits without proving their absence.
    unverified: bool,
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
    let Some(file) = changes.files.get(&finding.path) else {
        return untouched;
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
/// Returns the first store error. A retry can safely resume after partial writes.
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
) -> Result<(), sqlx::Error> {
    let mut groups = BTreeMap::<String, Vec<StoredFinding>>::new();
    for row in store.findings_for_pr(key).await? {
        if row.outcome_source.as_deref() == Some("feedback")
            || (row.outcome_source.as_deref() == Some("llm_judge")
                && row.final_head_sha.as_deref() == Some(final_head_sha))
        {
            continue;
        }
        groups.entry(row.head_sha.clone()).or_default().push(row);
    }
    let outcome_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |dur| dur.as_secs().cast_signed());
    for (posted, rows) in groups {
        let files = if posted == final_head_sha {
            Some(Comparison::default())
        } else {
            host.get_outcome_diff(&key.owner, &key.repo, &posted, final_head_sha)
                .await
                .ok()
                .and_then(|diff| {
                    Some(Comparison {
                        files: compare_files(&diff.diff, diff.inventory.as_deref())?,
                        unverified: diff.inventory.is_none()
                            || diff.diff.lines().any(|line| line == "GIT binary patch"),
                    })
                })
        };
        for row in rows {
            // A transient failure cannot invalidate a successful comparison
            // between the same two immutable revisions.
            let observed = classify(files.as_ref(), &row);
            let outcome = if matches!(observed, Verdict::Unknown)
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
            };
            if row.final_head_sha.as_deref() == Some(final_head_sha)
                && row.pr_state_at_eval.as_deref() == Some(pr_state)
                && row.outcome_source.as_deref() == Some("deterministic")
                && matches!(
                    (row.outcome.as_str(), outcome),
                    ("unknown", Verdict::Unknown)
                        | ("pending", Verdict::Pending)
                        | ("not_addressed", Verdict::NotAddressed)
                )
            {
                continue;
            }
            store
                .set_outcome_if_current(
                    &FindingKey {
                        finding_id: row.finding.finding_id,
                        review_id: row.review_id,
                    },
                    &Evaluation {
                        final_head_sha: final_head_sha.to_owned(),
                        outcome,
                        outcome_at,
                        outcome_reason: None,
                        outcome_source: EvaluationSource::Deterministic,
                        pr_state_at_eval: pr_state.to_owned(),
                    },
                    row.final_head_sha.as_deref(),
                )
                .await?;
        }
    }
    Ok(())
}
