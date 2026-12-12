//! Evaluate posted findings against the host compare API.
#![cfg(test)]
use ar_github::{Client, InstallationReviewHost};
use ar_index::findings::{
    Evaluation, EvaluationSource, Feedback, FeedbackVerb, Finding, FindingKey, FindingPr,
    ReviewRun, Verdict,
};
use ar_index::{FindingStore, InMemoryFindingStore};
use ar_orchestrator::outcomes::evaluate_pr_outcomes;
use core::error::Error;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const COMPARE: &str = "diff --git a/near b/near
@@ -15 +15 @@
-old
+new
diff --git a/far b/far
@@ -20 +20 @@
-old
+new
diff --git a/gone b/gone
deleted file mode 100644
diff --git a/gone b/gone
new file mode 120000
@@ -0,0 +1 @@
+target
diff --git a/old b/new
similarity index 100%
rename from old
rename to new
diff --git a/source b/copied
similarity index 100%
copy from source
copy to copied
diff --git a/created b/created
new file mode 100644
diff --git a/binary b/binary
Binary files a/binary and b/binary differ
diff --git a/literal b/literal
GIT binary patch
literal 0
HcmV?d00001
";

/// A finding on lines 10–12 at each posted head.
fn finding(file: &str) -> Finding {
    Finding {
        finding_id: file.into(),
        fp_anchor: "anchor".into(),
        fp_text: "text".into(),
        path: file.into(),
        line_start: 10,
        line_end: Some(12),
        severity: "error".into(),
        category: "correctness".into(),
        title: "issue".into(),
        message_excerpt: "short".into(),
    }
}

/// Split a posted head over two reviews and include a repeat marker.
async fn populate(store: &dyn FindingStore) -> Result<FindingPr, sqlx::Error> {
    let mut run = ReviewRun {
        pr: FindingPr {
            provider: "github".into(),
            owner: "o".into(),
            repo: "r".into(),
            pr_number: 1,
        },
        review_id: 1,
        head_sha: "first".into(),
        posted_at: 10,
        incremental: false,
        findings_posted: 4,
        errors: 4,
        warnings: 0,
        notes: 0,
        verifier_dropped: 0,
        cost_usd: 0.015,
    };
    store
        .record_findings(
            &run,
            &[
                "near", "far", "gone", "old", "binary", "literal", "new", "copied", "created",
            ]
            .map(finding),
        )
        .await?;
    store
        .record_feedback(
            &FindingKey {
                finding_id: "far".into(),
                review_id: 1,
            },
            &Feedback {
                actor_is_author: true,
                actor_login: "author".into(),
                created_at: 11,
                reason: None,
                source_comment_id: 7,
                verb: FeedbackVerb::Addressed,
            },
        )
        .await?;
    run.findings_posted = 1;
    run.errors = 1;
    for (id, head) in [(2, "first"), (3, "lost"), (4, "last"), (5, "invalid")] {
        run.review_id = id;
        run.head_sha = head.into();
        run.posted_at = id.cast_signed().saturating_add(10);
        store.record_findings(&run, &[finding("far")]).await?;
    }
    Ok(run.pr)
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert stored outcomes while setup errors propagate"
)]
async fn evaluate_once_per_posted_head() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    for (base, response) in [
        ("first", ResponseTemplate::new(200).set_body_string(COMPARE)),
        ("lost", ResponseTemplate::new(404)),
        (
            "invalid",
            ResponseTemplate::new(200).set_body_string("<html>Redirected</html>"),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/compare/{base}...last")))
            .respond_with(response)
            .expect(2)
            .mount(&server)
            .await;
    }
    let store = InMemoryFindingStore::new().await?;
    let pr = populate(&store).await?;
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    let rows = store.findings_for_pr(&pr).await?;
    let expected = [
        "pending",
        "addressed",
        "pending",
        "pending",
        "pending",
        "pending",
        "pending",
        "pending",
        "pending",
        "not_addressed",
        "unknown",
        "not_addressed",
        "unknown",
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, outcome) in rows.iter().zip(expected) {
        assert_eq!(row.outcome, outcome, "{}", row.finding.path);
        if outcome == "addressed" {
            assert_eq!(row.outcome_source.as_deref(), Some("feedback"));
            assert_eq!(row.outcome_at, Some(11));
        } else {
            assert_eq!(row.outcome_source.as_deref(), Some("deterministic"));
            assert_eq!(row.final_head_sha.as_deref(), Some("last"));
            assert_eq!(row.pr_state_at_eval.as_deref(), Some("merged"));
            assert!(row.outcome_at.is_some_and(|at| at > 11));
        }
    }
    // Seed a distinct timestamp so even a same-second rewrite fails.
    store
        .set_outcome(
            &FindingKey {
                finding_id: "far".into(),
                review_id: 4,
            },
            &Evaluation {
                final_head_sha: "last".into(),
                outcome: Verdict::NotAddressed,
                outcome_at: 42,
                outcome_reason: None,
                outcome_source: EvaluationSource::Deterministic,
                pr_state_at_eval: "merged".into(),
            },
        )
        .await?;
    let seeded = store.findings_for_pr(&pr).await?;
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    let again = store.findings_for_pr(&pr).await?;
    assert_eq!(format!("{seeded:?}"), format!("{again:?}"));
    assert_eq!(
        server
            .received_requests()
            .await
            .ok_or("missing requests")?
            .len(),
        6
    );
    Ok(())
}
