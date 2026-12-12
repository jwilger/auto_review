//! Persisted finding lifecycle across separate connections.
#![cfg(test)]
use ar_index::SqliteFindingStore;
use core::error::Error;

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions while setup errors propagate"
)]
async fn author_feedback_wins_after_reopen() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("findings.db");
    SqliteFindingStore::open(&path).await?;
    let pool = sqlx::SqlitePool::connect(path.to_str().ok_or("path")?).await?;
    sqlx::raw_sql("INSERT INTO review_runs VALUES ('github','o','r',1,7,'sha',10,0,1,1,0,0,0,0.1);
      INSERT INTO review_findings(finding_id,fp_anchor,fp_text,provider,owner,repo,pr_number,review_id,
       head_sha,path,line_start,severity,category,title,message_excerpt,posted_at)
       VALUES ('id','a','t','github','o','r',1,7,'sha','p',2,'error','correctness','t','m',10);
      INSERT INTO finding_feedback(provider,finding_id,review_id,verb,actor_login,actor_is_author,source_comment_id,created_at)
        VALUES ('github','id',7,'incorrect','author',1,1,11),('github','id',7,'addressed','other',0,2,12);")
        .execute(&pool).await?;
    SqliteFindingStore::open(&path).await?;
    let outcome: String = sqlx::query_scalar("SELECT outcome FROM review_findings")
        .fetch_one(&pool)
        .await?;
    assert_eq!(outcome, "dismissed_incorrect");
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions while setup errors propagate"
)]
async fn findings_preserve_feedback_and_scope() -> Result<(), Box<dyn Error>> {
    use ar_index::findings::{
        Evaluation, EvaluationSource, Feedback, FeedbackVerb, Finding, FindingKey, FindingPr,
        ReviewRun, Verdict,
    };
    use ar_index::{FindingStore, InMemoryFindingStore};
    let dir = tempfile::tempdir()?;
    let disk = SqliteFindingStore::open(&dir.path().join("findings.db")).await?;
    let memory = InMemoryFindingStore::new().await?;
    let stores: [&dyn FindingStore; 2] = [&disk, &memory];
    for store in stores {
        let mut run = ReviewRun {
            pr: FindingPr {
                provider: "github".into(),
                owner: "o".into(),
                repo: "r".into(),
                pr_number: 1,
            },
            review_id: 2,
            head_sha: "head".into(),
            posted_at: 10,
            incremental: false,
            findings_posted: 1,
            errors: 1,
            warnings: 0,
            notes: 0,
            verifier_dropped: 2,
            cost_usd: 0.015,
        };
        let findings = [Finding {
            finding_id: "id".into(),
            fp_anchor: "anchor".into(),
            fp_text: "text".into(),
            path: "a.rs".into(),
            line_start: 1,
            line_end: Some(2),
            severity: "error".into(),
            category: "correctness".into(),
            title: "issue".into(),
            message_excerpt: "short".into(),
        }];
        store.record_findings(&run, &findings).await?;
        let key = FindingKey {
            finding_id: "id".into(),
            review_id: 2,
        };
        let mut evaluation = Evaluation {
            final_head_sha: "last".into(),
            outcome: Verdict::NotAddressed,
            outcome_at: 11,
            outcome_reason: None,
            outcome_source: EvaluationSource::LlmJudge,
            pr_state_at_eval: "merged".into(),
        };
        store.set_outcome(&key, &evaluation).await?;
        evaluation.outcome = Verdict::Unknown;
        store.set_outcome(&key, &evaluation).await?;
        let [row]: [_; 1] = store
            .findings_for_pr(&run.pr)
            .await?
            .try_into()
            .map_err(|_rows| "expected one posted finding")?;
        assert_eq!(row.outcome, "not_addressed");
        assert_eq!(row.outcome_source.as_deref(), Some("llm_judge"));
        store.set_comment_id(&key, 9).await?;
        for (author, verb, created) in [
            (false, FeedbackVerb::Addressed, 12),
            (true, FeedbackVerb::Wontfix, 13),
            (false, FeedbackVerb::Incorrect, 14),
        ] {
            let reply = Feedback {
                actor_is_author: author,
                actor_login: author.to_string(),
                verb,
                created_at: created,
                reason: Some("test".into()),
                source_comment_id: 42,
            };
            store.record_feedback(&key, &reply).await?;
        }
        store.set_outcome(&key, &evaluation).await?;
        store.record_findings(&run, &findings).await?;
        run.review_id = 3;
        run.posted_at = 11;
        store.record_findings(&run, &findings).await?;
        let [old, new]: [_; 2] = store
            .findings_for_pr(&run.pr)
            .await?
            .try_into()
            .map_err(|_rows| "expected both reviews")?;
        assert_eq!(old.outcome, "dismissed_wont_fix");
        assert_eq!(old.outcome_source.as_deref(), Some("feedback"));
        assert_eq!(old.comment_id, Some(9));
        assert_eq!(new.outcome, "pending");
        run.pr.provider = "forgejo".into();
        assert!(store.findings_for_pr(&run.pr).await?.is_empty());
        assert_eq!(store.purge_older_than(11).await?, 1);
    }
    Ok(())
}
