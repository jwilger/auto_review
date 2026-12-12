//! Backfill against local hosts and a shared persistent store.
#![cfg(test)]

use core::error::Error;
use serde_json::json;
use std::env;
use std::process::Command;
use wiremock::matchers::{header, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const INSTALLATION: u64 = 42;
const PR: u64 = 1;

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail separately from setup"
)]
async fn backfill_uses_provider_and_final_head() -> Result<(), Box<dyn Error>> {
    let server = MockServer::start().await;
    let key = include_str!("../../ar-github/tests/app_jwt.rs")
        .split_once("const TEST_PRIVATE_KEY: &str = r#\"")
        .and_then(|(_, rest)| rest.split_once("\"#;"))
        .ok_or("test key")?
        .0;
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("findings.db");
    ar_index::SqliteFindingStore::open(&db).await?;
    let pool = sqlx::SqlitePool::connect(db.to_str().ok_or("path")?).await?;
    sqlx::raw_sql(
        "INSERT INTO review_runs VALUES
        ('github','o','r',1,1,'badc0de',1,0,0,0,0,0,0,0.1),
        ('forgejo','o','r',1,2,'deadbeef',1,0,0,0,0,0,0,0.1);
        INSERT INTO review_findings (finding_id,fp_anchor,fp_text,provider,owner,repo,pr_number,
          review_id,head_sha,path,line_start,severity,category,title,message_excerpt,posted_at)
          SELECT 'id','a','t',provider,owner,repo,pr_number,review_id,head_sha,'p',1,
            'warning','correctness','title','excerpt',posted_at FROM review_runs;",
    )
    .execute(&pool)
    .await?;
    mock_github_and_judge(&server).await;
    for (provider, prefix, status) in [("forgejo", "/api/v1", "closed"), ("github", "", "merged")] {
        Mock::given(path(format!("{prefix}/repos/o/r/pulls/1")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "number":PR,"title":"fixture","state":"closed","merged":status=="merged","merge_commit_sha":"cafebabe",
                "head":{"ref":"topic","sha":"deadbeef"},"base":{"ref":"main","sha":"abcdef12"}
            }))).mount(&server).await;
        let mut command = Command::new(env!("CARGO_BIN_EXE_auto-review"));
        command
            .env_clear()
            // The Nix sandbox supplies its CA bundle here even for local HTTP clients.
            .envs(env::var_os("SSL_CERT_FILE").map(|path| ("SSL_CERT_FILE", path)))
            .env("AR_FINDINGS_DB", &db)
            .env("GITHUB_API_URL", server.uri())
            .env("GITHUB_APP_ID", " 12345 ")
            .env("GITHUB_APP_PRIVATE_KEY", key)
            .env("FORGEJO_BASE_URL", server.uri())
            .env("AR_FORGEJO_TOKEN", "fixture")
            .env("AR_OUTCOME_EVALUATION", "0")
            .args([
                "outcomes",
                "evaluate",
                "--provider",
                provider,
                "--repo",
                "o/r",
                "--pr",
                "1",
            ]);
        let output = command.output()?;
        assert!(output.status.success(), "{output:?}");
        let counts = String::from_utf8(output.stdout)?;
        if provider == "github" {
            assert!(counts.contains("unknown=1"), "{counts}");
            let retry = command
                .env("LLM_BASE_URL", server.uri())
                .env("LLM_CHEAP_MODEL", "fixture")
                .output()?;
            assert!(retry.status.success(), "{retry:?}");
            let updated = String::from_utf8(retry.stdout)?;
            assert!(
                updated.lines().any(|line| line == "addressed=1"),
                "{updated}"
            );
        } else {
            assert!(
                counts.contains("not_addressed=1") && counts.contains("unknown=0"),
                "{counts}"
            );
        }
        let row: (String, String) = sqlx::query_as(
            "SELECT final_head_sha,pr_state_at_eval FROM review_findings WHERE provider=?",
        )
        .bind(provider)
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, ("deadbeef".to_owned(), status.to_owned()));
    }
    Ok(())
}

async fn mock_github_and_judge(server: &MockServer) {
    for (route, body) in [
        ("/repos/o/r/installation", json!({"id":INSTALLATION})),
        (
            "/app/installations/42/access_tokens",
            json!({"token":"fixture","expires_at":"2099-01-01T00:00:00Z"}),
        ),
    ] {
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
    let compare = "/repos/o/r/compare/badc0de...deadbeef";
    Mock::given(path(compare))
        .and(header("accept", "application/vnd.github.v3.diff"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("diff --git a/p b/p\n@@ -1 +1 @@\n-x\n+y\n"),
        )
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(path(compare))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "merge_base_commit":{"sha":"badc0de"},
            "files":[{"filename":"p","status":"modified","additions":PR,"deletions":PR}]
        })))
        .mount(server)
        .await;
    Mock::given(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
       "choices":[{"message":{"content":json!({"verdicts":[{"index":u8::MIN,"verdict":"addressed","reason":"fixed"}]}).to_string()}}]
    }))).expect(1).mount(server).await;
}
