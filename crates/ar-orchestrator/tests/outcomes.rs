//! Evaluate posted findings against the host compare API.
#![cfg(test)]
extern crate alloc;
use alloc::sync::Arc;
use ar_github::{Client, InstallationReviewHost};
use ar_index::findings::{
    Evaluation, EvaluationSource, Feedback, FeedbackVerb, Finding, FindingKey, FindingPr,
    ReviewRun, Verdict,
};
use ar_index::{FindingStore, InMemoryFindingStore};
use ar_llm::testing::ScriptedProvider;
use ar_orchestrator::outcomes::{
    evaluate_pr_outcomes, EvaluationError, EvaluationResult, FindingOutcome, OutcomeJudge,
    OutcomeObserver,
};
use ar_review::ReviewSeverity;
use core::error::Error;
use core::future;
use core::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use wiremock::matchers::{header, method, path, query_param};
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
index e69de29..0000000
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
index 0000000..e69de29
diff --git a/mode b/mode
old mode 100644
new mode 100755
diff --git a/binary b/binary
Binary files a/binary and b/binary differ
";

/// Distinguish batch count from the number of findings sent.
#[derive(Default)]
struct JudgeCalls(AtomicUsize);

impl OutcomeObserver for JudgeCalls {
    fn evaluation(&self, _: EvaluationResult) {}
    fn finding(&self, _: FindingOutcome, _: ReviewSeverity) {}
    fn judge_call(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// Hold the first response until the concurrent close has committed.
struct DelayedJudge {
    provider: ScriptedProvider,
    release: Notify,
    started: Notify,
}

#[async_trait::async_trait]
impl ar_llm::LlmProvider for DelayedJudge {
    async fn complete(
        &self,
        req: ar_llm::CompleteRequest,
    ) -> Result<ar_llm::CompleteResponse, ar_llm::Error> {
        self.started.notify_one();
        self.release.notified().await;
        self.provider.complete(req).await
    }
}

/// Interrupt the evaluator after the first successful batch.
struct PauseSecond {
    first: ScriptedProvider,
    second: Notify,
}

#[async_trait::async_trait]
impl ar_llm::LlmProvider for PauseSecond {
    async fn complete(
        &self,
        req: ar_llm::CompleteRequest,
    ) -> Result<ar_llm::CompleteResponse, ar_llm::Error> {
        if self.first.call_count() == 0 {
            self.first.complete(req).await
        } else {
            self.second.notify_one();
            future::pending().await
        }
    }
}

/// Independent evidence of which files and edits the compare must cover.
fn inventory(base: &str) -> serde_json::Value {
    let file = |name: &str, status: &str, added: u32, deleted: u32| serde_json::json!({"filename":name,"status":status,"additions":added,"deletions":deleted});
    let mut files = match base {
        "first" => vec![
            file("near", "modified", 1, 1),
            file("far", "modified", 1, 1),
            file("gone", "changed", 1, 0),
            file("new", "renamed", 0, 0),
            file("copied", "copied", 0, 0),
            file("created", "added", 0, 0),
            file("mode", "modified", 0, 0),
            file("binary", "modified", 0, 0),
        ],
        "missing" | "capped" | "lost" => vec![
            file("a", "modified", 1, 1),
            file("far", "modified", 1, 1),
            file("gone", "removed", 0, 1),
            file("new", "renamed", 0, 0),
            file("created", "modified", 1, 1),
        ],
        "short" => vec![file("far", "modified", 2, 2)],
        "rename" => vec![file("b", "renamed", 0, 0)],
        "literal" | "cut" | "partial" => vec![file("far", "modified", 0, 0)],
        _ => vec![file("other", "added", 0, 0)],
    };
    if base == "capped" {
        for n in files.len()..300 {
            files.push(file(&format!("extra{n}"), "added", 1, 0));
        }
    }
    for entry in &mut files {
        match entry["status"].as_str() {
            Some("renamed") => {
                entry["previous_filename"] =
                    serde_json::json!(if base == "rename" { "a" } else { "old" });
            }
            Some("copied") => entry["previous_filename"] = serde_json::json!("source"),
            _ => (),
        }
    }
    serde_json::Value::Array(files)
}

/// GitHub serves metadata and a diff on the same route.
async fn comparisons(server: &MockServer) {
    compare_to(server, "last").await;
}

/// Serve the same edits against a later head to exercise the PR allowance.
async fn compare_to(server: &MockServer, head: &str) {
    for (base, response) in [
        ("first", ResponseTemplate::new(200).set_body_string(COMPARE)),
        (
            "partial",
            ResponseTemplate::new(200).set_body_string("diff --git a/far b/far\n@@ -10 +10 @@\n"),
        ),
        ("rewritten", ResponseTemplate::new(200).set_body_string("")),
        (
            "cut",
            ResponseTemplate::new(200)
                .set_body_string("diff --git a/far b/far\nindex ab12..cd34 100644\n"),
        ),
        (
            "cutbinary",
            ResponseTemplate::new(200)
                .set_body_string("diff --git a/other b/other\nGIT binary patch\n"),
        ),
        (
            "cutnew",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/other b/other\nnew file mode 100644\n--- /dev/null\n+++ b/other\n",
            ),
        ),
        (
            "badbinary",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/other b/other\nGIT binary patch\nliteral 1\nA.....\n\n",
            ),
        ),
        (
            "nonempty",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/other b/other\nnew file mode 100644\nindex 0000000..ce01362\n",
            ),
        ),
        (
            "opaque",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/other b/other\nGIT binary patch\nliteral 1\nA00000\n\n",
            ),
        ),
        (
            "literal",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/far b/far
GIT binary patch
literal 6
NcmYdHD@iS4000Or0uulL

literal 7
OcmYdFP0KGzWdHyQ?E-WF

",
            ),
        ),
        (
            "rename",
            ResponseTemplate::new(200).set_body_string(
                "diff --git a/a b/b\nsimilarity index 80%\nrename from a\nrename to b\n",
            ),
        ),
        (
            "missing",
            ResponseTemplate::new(200).set_body_string("diff --git a/a b/a\n@@ -1 +1 @@\n-x\n+y\n"),
        ),
        (
            "short",
            ResponseTemplate::new(200)
                .set_body_string("diff --git a/far b/far\n@@ -1 +1 @@\n-x\n+y\n"),
        ),
        ("capped", ResponseTemplate::new(200).set_body_string("")),
        ("lost", ResponseTemplate::new(404)),
        (
            "invalid",
            ResponseTemplate::new(200).set_body_string("<html>Redirected</html>"),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/compare/{base}...{head}")))
            .and(header("accept", "application/vnd.github.v3.diff"))
            .respond_with(response)
            .with_priority(1)
            .mount(server)
            .await;
        let merge_base = if base == "rewritten" { "older" } else { base };
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/compare/{base}...{head}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"merge_base_commit":{"sha":merge_base},"files":inventory(base)}),
            ))
            .mount(server)
            .await;
    }
}

/// A file-level finding on created, otherwise lines 10–12.
fn finding(file: &str) -> Finding {
    Finding {
        finding_id: file.into(),
        fp_anchor: "anchor".into(),
        fp_text: "text".into(),
        path: file.into(),
        line_start: if file == "created" { 0 } else { 10 },
        line_end: (file != "created").then_some(12),
        severity: "error".into(),
        category: "correctness".into(),
        title: "issue".into(),
        message_excerpt: "short".into(),
    }
}

/// Split a posted head over two reviews and include a repeat marker.
async fn populate(store: &dyn FindingStore) -> Result<FindingPr, sqlx::Error> {
    populate_with(store, finding).await
}

/// A recreated file is relevant to a file-level finding even if its old line is gone.
fn for_judge(file: &str) -> Finding {
    let mut row = finding(file);
    if file == "gone" {
        row.line_start = 0;
        row.line_end = None;
    }
    row
}

/// Use the same PR history with the requested scope for each finding.
async fn populate_with(
    store: &dyn FindingStore,
    fixture: fn(&str) -> Finding,
) -> Result<FindingPr, sqlx::Error> {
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
                "near", "far", "gone", "old", "binary", "new", "copied", "created", "mode",
            ]
            .map(fixture),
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
    for (id, head) in [
        (2, "first"),
        (3, "lost"),
        (4, "last"),
        (5, "invalid"),
        (6, "partial"),
        (7, "rewritten"),
        (8, "cut"),
        (9, "cutbinary"),
        (10, "cutnew"),
        (11, "badbinary"),
        (12, "nonempty"),
        (13, "opaque"),
        (14, "literal"),
        (15, "rename"),
        (16, "missing"),
        (17, "short"),
        (18, "capped"),
    ] {
        run.review_id = id;
        run.head_sha = head.into();
        run.posted_at = id.cast_signed().saturating_add(10);
        if matches!(head, "missing" | "capped" | "lost") {
            store
                .record_findings(&run, &["far", "gone", "old", "new", "created"].map(finding))
                .await?;
        } else {
            store.record_findings(&run, &[finding("far")]).await?;
        }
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
    comparisons(&server).await;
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
        "unknown", // ordinary line edit with failed rendering
        "pending", // removal
        "pending", // rename source
        "pending", // rename target
        "pending", // file-level edit
        "not_addressed",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "unknown",
        "pending",
        "unknown",
        // Missing sections and inventory cap each exercise the same five paths.
        "unknown", // far, missing
        "pending", // gone
        "pending", // old
        "pending", // new
        "pending", // created
        "unknown", // far, incomplete hunk inventory
        "unknown", // far, capped
        "pending", // gone
        "pending", // old
        "pending", // new
        "pending", // created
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
            .iter()
            .filter(|request| request
                .headers
                .get("accept")
                .is_some_and(|value| value == "application/vnd.github.v3.diff"))
            .count(),
        30
    );
    server.reset().await;
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    assert_eq!(
        format!("{seeded:?}"),
        format!("{:?}", store.findings_for_pr(&pr).await?)
    );
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert the public outcome after restoring an old database"
)]
async fn legacy_changed_files_need_judgment() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("old.sqlite");
    let original = ar_index::SqliteFindingStore::open(&db).await?;
    let pr = populate(&original).await?;
    drop(original);
    let pool = sqlx::SqlitePool::connect(db.to_str().ok_or("path")?).await?;
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pragma_table_info('review_findings') WHERE name='coordinate_version')").fetch_one(&pool).await? {
        sqlx::query("ALTER TABLE review_findings DROP COLUMN coordinate_version").execute(&pool).await?;
    }
    pool.close().await;
    let store = ar_index::SqliteFindingStore::open(&db).await?;
    let server = MockServer::start().await;
    comparisons(&server).await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    let rows = store.findings_for_pr(&pr).await?;
    let far = rows
        .iter()
        .find(|row| row.review_id == 2)
        .ok_or("legacy row")?;
    assert_eq!(far.outcome, "pending");
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/o/r/compare/first..next.diff"))
        .respond_with(ResponseTemplate::new(200).set_body_string(""))
        .expect(1)
        .mount(&server)
        .await;
    for (head, id) in [("first", "1"), ("next", "2")] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/repos/o/r/git/trees/{head}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "truncated": false,
                "tree":[{"type":"blob","path":"far","sha":id.repeat(40),"mode":"100644"}]
            })))
            .mount(&server)
            .await;
    }
    let forgejo = ar_forgejo::Client::new(&server.uri(), "test")?;
    evaluate_pr_outcomes(&forgejo, &store, &pr, "next", "merged").await?;
    let forgejo_rows = store.findings_for_pr(&pr).await?;
    let legacy = forgejo_rows
        .iter()
        .find(|row| row.review_id == 2)
        .ok_or("legacy")?;
    assert_eq!(legacy.outcome, "pending");
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert direct comparison for a rewritten Forgejo branch"
)]
async fn forgejo_compares_trees() -> Result<(), Box<dyn Error>> {
    let store = InMemoryFindingStore::new().await?;
    let pr = populate(&store).await?;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/o/r/compare/rewritten..last.diff"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "diff --git a/far b/far\ndeleted file mode 100644\nindex e69de29..0000000\n",
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/o/r/compare/first..last.diff"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("diff --git a/near b/near\n@@ -10 +10 @@\n-x\n+y\ndiff --git a/old b/old\n@@ -1 +1 @@\n-a\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/o/r/compare/partial..last.diff"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("diff --git a/near b/near\n@@ -1 +1 @@\n-x\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    for (sha, changed, mode) in [
        ("lost", "1", "100644"),
        ("partial", "2", "100755"),
        ("first", "1", "100644"),
        ("last", "2", "100755"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/repos/o/r/git/trees/{sha}")))
            .and(query_param("recursive", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "truncated": false,
                "tree":[
                    {"type":"blob","path":"binary","sha":"a".repeat(40),"mode":"100644"},
                    {"type":"blob","path":"far","sha":changed.repeat(40),"mode":"100644"},
                    {"type":"blob","path":"created","sha":changed.repeat(40),"mode":"100644"},
                    {"type":"blob","path":"new","sha":"c".repeat(40),"mode":if sha == "last" {"120000"} else {"100644"}},
                    {"type":"blob","path":"gone","sha":"c".repeat(40),"mode":mode}
                ]
            })))
            .mount(&server)
            .await;
    }
    let host = ar_forgejo::Client::new(&server.uri(), "test")?;
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    let rows = store.findings_for_pr(&pr).await?;
    let removed = rows
        .iter()
        .find(|row| row.head_sha == "rewritten")
        .ok_or("rewritten")?;
    assert_eq!(removed.outcome, "pending");
    let partial = rows
        .iter()
        .find(|row| row.head_sha == "partial")
        .ok_or("partial")?;
    assert_eq!(partial.outcome, "not_addressed");
    let omitted = rows
        .iter()
        .find(|row| row.review_id == 2)
        .ok_or("omitted far")?;
    assert_eq!(omitted.outcome, "unknown");
    let changed = rows
        .iter()
        .find(|row| row.finding.path == "near")
        .ok_or("changed near")?;
    assert_eq!(changed.outcome, "pending");
    for (name, expected) in [
        ("binary", "not_addressed"),
        ("new", "pending"),
        ("gone", "unknown"),
        ("created", "pending"),
        ("old", "unknown"),
    ] {
        let row = rows
            .iter()
            .find(|row| row.finding.path == name)
            .ok_or("unverified file")?;
        assert_eq!(row.outcome, expected, "{name}");
    }
    for row in rows.iter().filter(|row| row.head_sha == "lost") {
        let expected = match row.finding.path.as_str() {
            "created" | "new" => "pending",
            _ => "unknown",
        };
        assert_eq!(row.outcome, expected, "missing diff {}", row.finding.path);
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert stored outcomes while setup errors propagate"
)]
async fn failed_overlap_preserves_the_judge_queue() -> Result<(), Box<dyn Error>> {
    for failed_sha in ["last", "previous", "next"] {
        let store = InMemoryFindingStore::new().await?;
        let pr = populate(&store).await?;
        let down = MockServer::start().await;
        let started = Arc::new(Notify::new());
        let signal = Arc::clone(&started);
        Mock::given(method("GET"))
            .respond_with(move |_: &wiremock::Request| {
                signal.notify_one();
                ResponseTemplate::new(503)
            })
            .mount(&down)
            .await;
        let unavailable =
            InstallationReviewHost::new(Client::new(&down.uri(), "app")?, "installation");
        let failed = evaluate_pr_outcomes(&unavailable, &store, &pr, failed_sha, "merged");
        tokio::pin!(failed);
        // Stop polling the failing evaluation after it has read the rows
        // and started a request, until the successful evaluation commits.
        tokio::select! {
            () = started.notified() => (),
            result = &mut failed => {
                result?;
                return Err("evaluation completed before the overlap".into());
            }
        }
        let server = MockServer::start().await;
        let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
        comparisons(&server).await;
        evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
        let result = failed.await;
        if failed_sha == "last" {
            result?;
        } else {
            assert_eq!(
                result.err().map(|err| err.to_string()).as_deref(),
                Some("final head conflict: refresh the pull request before retrying")
            );
        }
        let rows = store.findings_for_pr(&pr).await?;
        let near = rows
            .iter()
            .find(|row| row.finding.path == "near")
            .ok_or("missing near")?;
        assert_eq!(near.final_head_sha.as_deref(), Some("last"));
        assert_eq!(near.outcome, "pending");
        if failed_sha == "next" {
            evaluate_pr_outcomes(&unavailable, &store, &pr, "next", "merged").await?;
            let retried = store.findings_for_pr(&pr).await?;
            assert!(retried
                .iter()
                .filter(|row| row.outcome_source.as_deref() != Some("feedback"))
                .all(|row| row.final_head_sha.as_deref() == Some("next")));
        }
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert outcomes while fixture errors propagate"
)]
async fn judge_touched_findings() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    let store = InMemoryFindingStore::new().await?;
    let pr = populate_with(&store, for_judge).await?;
    let reply = serde_json::json!({"verdicts":[
        {"index":u8::MIN,"verdict":"addressed","reason":"\u{e9}".repeat(501)},
        {"index":u8::from(true),"verdict":"not_addressed","reason":"still present"}
    ]})
    .to_string();
    let model = Arc::new(ScriptedProvider::new(vec![&reply]));
    let llm = ar_llm::Router::new().with(
        ar_llm::ModelTier::Cheap,
        Arc::<ScriptedProvider>::clone(&model),
    );
    let calls = JudgeCalls::default();
    let judge = OutcomeJudge::new(&llm, 2).with_observer(&calls);
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    let rows = store.findings_for_pr(&pr).await?;
    let near = rows.first().ok_or("no rows")?;
    assert_eq!(near.outcome, "addressed");
    assert_eq!(near.outcome_source.as_deref(), Some("llm_judge"));
    assert_eq!(near.outcome_reason, Some("\u{e9}".repeat(500)));
    let gone = rows.get(2).ok_or("no removal")?;
    assert_eq!(gone.outcome, "not_addressed");
    assert_eq!(gone.outcome_reason.as_deref(), Some("still present"));
    assert!(rows.iter().all(|row| row.outcome != "pending"));
    assert_eq!(model.call_count(), 1);
    assert_eq!(calls.0.load(Ordering::Relaxed), model.call_count());
    let requests = model.requests();
    let request = requests.first().ok_or("no request")?;
    let prompt = &request.messages.first().ok_or("no prompt")?.content;
    for required in [
        "issue",
        "short",
        "near",
        "10",
        "12",
        "@@ -15 +15 @@",
        "+target",
    ] {
        assert!(prompt.contains(required), "{required}");
    }
    assert!(!prompt.contains("@@ -20 +20 @@"));
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert judgments while fixture errors propagate"
)]
async fn judge_budget_survives_replay() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    let store = InMemoryFindingStore::new().await?;
    let pr = populate_with(&store, for_judge).await?;
    let model = Arc::new(ScriptedProvider::new(vec![
        r#"{"verdicts":[{"index":0,"verdict":"addressed","reason":"fixed"}]}"#,
    ]));
    let llm = ar_llm::Router::new().with(
        ar_llm::ModelTier::Cheap,
        Arc::<ScriptedProvider>::clone(&model),
    );
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    OutcomeJudge::new(&llm, 0)
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    assert!(store
        .findings_for_pr(&pr)
        .await?
        .iter()
        .all(|row| row.outcome != "pending"));
    assert_eq!(model.call_count(), 0);
    let judge = OutcomeJudge::new(&llm, 1);
    let mut judged_at = None;
    for state in ["open", "merged"] {
        judge
            .evaluate_pr_outcomes(&host, &store, &pr, "last", state)
            .await?;
        let rows = store.findings_for_pr(&pr).await?;
        let paid = rows.first().ok_or("no rows")?;
        assert_eq!(paid.outcome, "addressed");
        assert_eq!(paid.pr_state_at_eval.as_deref(), Some(state));
        assert_eq!(paid.outcome_reason.as_deref(), Some("fixed"));
        assert_eq!(paid.outcome_at, *judged_at.get_or_insert(paid.outcome_at));
        assert_eq!(model.call_count(), 1);
        assert_eq!(rows.get(2).ok_or("no removal")?.outcome, "unknown");
    }
    compare_to(&server, "later").await;
    for head in ["later", "last"] {
        judge
            .evaluate_pr_outcomes(&host, &store, &pr, head, "merged")
            .await?;
    }
    let restored = store.findings_for_pr(&pr).await?;
    let first = restored.first().ok_or("no replayed finding")?;
    assert_eq!(first.outcome, "addressed");
    assert_eq!(first.outcome_reason.as_deref(), Some("fixed"));
    assert_eq!(first.outcome_source.as_deref(), Some("llm_judge"));
    assert_eq!(model.call_count(), 1);
    store
        .record_feedback(
            &FindingKey {
                finding_id: "near".into(),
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
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    assert_eq!(model.call_count(), 1);
    let requests = model.requests();
    let prompt = &requests
        .first()
        .ok_or("no request")?
        .messages
        .first()
        .ok_or("no prompt")?
        .content;
    assert_eq!(prompt.matches("<<<UNTRUSTED_DATA ").count(), 5);
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert submitted items while propagating fixture errors"
)]
async fn judgment_limit_is_shared_between_evaluators_and_heads() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    compare_to(&server, "later").await;
    let store = InMemoryFindingStore::new().await?;
    let pr = populate_with(&store, for_judge).await?;
    let model = Arc::new(ScriptedProvider::new(vec![r#"{"verdicts":[]}"#]));
    let llm = ar_llm::Router::new().with(
        ar_llm::ModelTier::Cheap,
        Arc::<ScriptedProvider>::clone(&model),
    );
    let judge = OutcomeJudge::new(&llm, 1);
    let evaluate = || judge.evaluate_pr_outcomes(&host, &store, &pr, "last", "merged");
    tokio::try_join!(evaluate(), evaluate())?;
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "later", "merged")
        .await?;
    let requests = model.requests();
    let submitted: usize = requests
        .iter()
        .flat_map(|request| &request.messages)
        .map(|message| message.content.matches("<<<UNTRUSTED_DATA ").count())
        .sum();
    assert_eq!(submitted, 5);
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert provider calls while fixture errors propagate"
)]
async fn judge_requires_current_evidence() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    let store = InMemoryFindingStore::new().await?;
    let pr = populate_with(&store, for_judge).await?;
    evaluate_pr_outcomes(&host, &store, &pr, "last", "merged").await?;
    let model = Arc::new(ScriptedProvider::new(vec![
        r#"{"verdicts":[{"index":0,"verdict":"addressed","reason":"fixed"}]}"#,
    ]));
    let llm = ar_llm::Router::new().with(
        ar_llm::ModelTier::Cheap,
        Arc::<ScriptedProvider>::clone(&model),
    );
    let judge = OutcomeJudge::new(&llm, 1);
    // Retain the overlapping patch, but remove the independent path evidence.
    server.reset().await;
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    let failed_rows = store.findings_for_pr(&pr).await?;
    let failed_near = failed_rows.first().ok_or("missing failed comparison")?;
    assert_eq!(failed_near.outcome, "unknown");
    assert_eq!(failed_near.outcome_source.as_deref(), Some("skipped"));
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    let twice = store.findings_for_pr(&pr).await?;
    let repeated = twice.first().ok_or("missing repeated failure")?;
    assert_eq!(repeated.outcome_source.as_deref(), Some("skipped"));
    assert_eq!(repeated.outcome_at, failed_near.outcome_at);
    assert_eq!(model.call_count(), 0);
    let route = "/repos/o/r/compare/first...last";
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("accept", "application/vnd.github.v3.diff"))
        .respond_with(ResponseTemplate::new(200).set_body_string(COMPARE))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"merge_base_commit":{"sha":"first"},"files":[]})),
        )
        .mount(&server)
        .await;
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    assert_eq!(model.call_count(), 0);
    let rows = store.findings_for_pr(&pr).await?;
    let near = rows.first().ok_or("missing near")?;
    assert_eq!(near.outcome, "unknown");
    assert_eq!(near.outcome_source.as_deref(), Some("skipped"));
    server.reset().await;
    comparisons(&server).await;
    judge
        .evaluate_pr_outcomes(&host, &store, &pr, "last", "merged")
        .await?;
    assert_eq!(model.call_count(), 1);
    let retried = store.findings_for_pr(&pr).await?;
    assert_eq!(retried.first().ok_or("missing retry")?.outcome, "addressed");
    assert_eq!(store.recorded_judgment_slots(&pr).await?, 1);
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert durable outcomes while fixture errors propagate"
)]
async fn judge_persists_each_batch() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    let store = InMemoryFindingStore::new().await?;
    let pr = populate_with(&store, for_judge).await?;
    let run = ReviewRun {
        pr: FindingPr {
            provider: "github".into(),
            owner: "o".into(),
            repo: "r".into(),
            pr_number: 1,
        },
        review_id: 100,
        head_sha: "first".into(),
        posted_at: 100,
        incremental: false,
        findings_posted: 10,
        errors: 10,
        warnings: 0,
        notes: 0,
        verifier_dropped: 0,
        cost_usd: 0.015,
    };
    let findings = (u8::MIN..10)
        .map(|id| Finding {
            finding_id: format!("repeat-{id}"),
            ..finding("near")
        })
        .collect::<Vec<_>>();
    store.record_findings(&run, &findings).await?;
    let model = Arc::new(PauseSecond {
        first: ScriptedProvider::new(vec![
            r#"{"verdicts":[{"index":0,"verdict":"addressed","reason":"fixed"}]}"#,
        ]),
        second: Notify::new(),
    });
    let llm =
        ar_llm::Router::new().with(ar_llm::ModelTier::Cheap, Arc::<PauseSecond>::clone(&model));
    let judge = OutcomeJudge::new(&llm, 12);
    tokio::select! {
        () = model.second.notified() => (),
        result = judge.evaluate_pr_outcomes(&host,&store,&pr,"last","merged") => {
            result?;
            return Err("missing second batch".into());
        }
    }
    let rows = store.findings_for_pr(&pr).await?;
    assert_eq!(
        rows.iter()
            .filter(|row| row.outcome_source.as_deref() == Some("llm_judge"))
            .count(),
        10
    );
    assert_eq!(rows.first().ok_or("missing near")?.outcome, "addressed");
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assert concurrent outcomes while fixture errors propagate"
)]
async fn judge_finishing_after_merge_keeps_closed_state() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let host = InstallationReviewHost::new(Client::new(&server.uri(), "app")?, "installation");
    comparisons(&server).await;
    // Legacy merged findings can lack an observation until the next evaluation.
    let legacy_store = InMemoryFindingStore::new().await?;
    let legacy_pr = populate(&legacy_store).await?;
    legacy_store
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
    assert!(matches!(
        evaluate_pr_outcomes(&host, &legacy_store, &legacy_pr, "older", "closed").await,
        Err(EvaluationError::HeadConflict)
    ));
    evaluate_pr_outcomes(&host, &legacy_store, &legacy_pr, "last", "closed").await?;
    assert!(legacy_store
        .findings_for_pr(&legacy_pr)
        .await?
        .iter()
        .filter(|row| row.outcome_source.as_deref() != Some("feedback"))
        .all(|row| row.pr_state_at_eval.as_deref() == Some("merged")));
    for state in ["closed", "merged"] {
        let store = InMemoryFindingStore::new().await?;
        let pr = populate_with(&store, for_judge).await?;
        let model = Arc::new(DelayedJudge {
            provider: ScriptedProvider::new(vec![
                r#"{"verdicts":[{"index":0,"verdict":"addressed","reason":"fixed"}]}"#,
            ]),
            started: Notify::new(),
            release: Notify::new(),
        });
        let llm = ar_llm::Router::new()
            .with(ar_llm::ModelTier::Cheap, Arc::<DelayedJudge>::clone(&model));
        let judge = OutcomeJudge::new(&llm, 1);
        let open = judge.evaluate_pr_outcomes(&host, &store, &pr, "last", "open");
        tokio::pin!(open);
        tokio::select! {
            () = model.started.notified() => (),
            result = &mut open => {
                result?;
                return Err("missing open judgment".into());
            }
        }
        judge
            .evaluate_pr_outcomes(&host, &store, &pr, "last", state)
            .await?;
        model.release.notify_one();
        open.await?;
        let rows = store.findings_for_pr(&pr).await?;
        let near = rows.first().ok_or("missing near")?;
        assert_eq!(near.outcome, "addressed");
        assert_eq!(near.outcome_reason.as_deref(), Some("fixed"));
        assert_eq!(near.pr_state_at_eval.as_deref(), Some(state));
        assert!(rows
            .iter()
            .filter(|row| row.outcome_source.as_deref() != Some("feedback"))
            .all(|row| row.pr_state_at_eval.as_deref() == Some(state)));
        // A delayed unmerged close must never demote a recorded merge.
        judge
            .evaluate_pr_outcomes(&host, &store, &pr, "last", "closed")
            .await?;
        assert!(store
            .findings_for_pr(&pr)
            .await?
            .iter()
            .filter(|row| row.outcome_source.as_deref() != Some("feedback"))
            .all(|row| row.pr_state_at_eval.as_deref() == Some(state)));
        assert_eq!(model.provider.call_count(), 1);
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions while setup errors propagate"
)]
async fn judge_superseded_comparison_cannot_reserve_or_publish() -> Result<(), Box<dyn Error>> {
    let store = InMemoryFindingStore::new().await?;
    let pr = populate(&store).await?;
    let key = FindingKey {
        finding_id: "near".into(),
        review_id: 1,
    };
    // Interleave at the compare boundary, before either evaluator reserves.
    store.begin_evaluation(&pr, "a", "open").await?;
    store.begin_evaluation(&pr, "b", "merged").await?;
    let stale = store.reserve_judgment(&key, "a", 1).await?;
    let current = store.reserve_judgment(&key, "b", 1).await?;
    let mut result = Evaluation {
        final_head_sha: "a".into(),
        outcome: Verdict::Unknown,
        outcome_at: 13,
        outcome_reason: None,
        outcome_source: EvaluationSource::Skipped,
        pr_state_at_eval: "open".into(),
    };
    store.set_outcome_if_current(&key, &result, None).await?;
    result.final_head_sha = "b".into();
    result.outcome_source = EvaluationSource::LlmJudge;
    result.outcome = Verdict::Addressed;
    result.pr_state_at_eval = "merged".into();
    store.set_outcome_if_current(&key, &result, None).await?;
    let row = store
        .findings_for_pr(&pr)
        .await?
        .into_iter()
        .find(|row| row.finding.finding_id == key.finding_id && row.review_id == 1)
        .ok_or("near")?;
    assert_eq!(
        (
            stale,
            current,
            row.final_head_sha.as_deref(),
            row.outcome.as_str()
        ),
        (false, true, Some("b"), "addressed")
    );
    Ok(())
}
