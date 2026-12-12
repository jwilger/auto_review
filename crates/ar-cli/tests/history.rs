//! Retention exercised through the operator's CLI.
#![cfg(test)]

use core::error::Error;
use sqlx::sqlite::SqliteConnectOptions;
use std::fs;
use std::process::Command;

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn t6_history_purge_covers_findings() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("custom.db");
    ar_index::SqliteFindingStore::open(&db).await?;
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await?;
    sqlx::raw_sql(
        "INSERT INTO review_runs VALUES
        ('github','o','r',1,1,'sha',1,0,0,0,0,0,0,0.1),
        ('github','o','r',1,2,'sha',4102444800,0,0,0,0,0,0,0.1);
        INSERT INTO review_findings (finding_id,fp_anchor,fp_text,provider,owner,repo,pr_number,
          review_id,head_sha,path,line_start,severity,category,title,message_excerpt,posted_at)
          SELECT 'id','a','t',provider,owner,repo,pr_number,review_id,head_sha,'p',1,
            'warning','correctness','title','excerpt',posted_at FROM review_runs;
        INSERT INTO finding_feedback(provider,finding_id,review_id,verb,actor_login,
          actor_is_author,source_comment_id,created_at)
          SELECT provider,finding_id,review_id,'addressed','a',1,42,posted_at FROM review_findings;",
    )
    .execute(&pool)
    .await?;
    for dry in [true, false] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_auto-review"));
        cmd.env("AR_FINDINGS_DB", &db)
            .env("AR_HISTORY_DB", dir.path().join("history.db"))
            .args(["history", "purge", "--older-than-days", "90"]);
        if dry {
            cmd.arg("--dry-run");
        }
        let output = cmd.output()?;
        assert!(output.status.success(), "{output:?}");
        if dry {
            let preview = String::from_utf8(output.stdout)?;
            assert!(preview.contains("Would purge 1 review run(s)"), "{preview}");
            assert!(preview.contains("findings and feedback"), "{preview}");
        }
        let remaining: Vec<i64> =
            sqlx::query_scalar("SELECT posted_at FROM review_runs ORDER BY posted_at")
                .fetch_all(&pool)
                .await?;
        let feedback: Vec<i64> =
            sqlx::query_scalar("SELECT created_at FROM finding_feedback ORDER BY created_at")
                .fetch_all(&pool)
                .await?;
        let findings: Vec<i64> =
            sqlx::query_scalar("SELECT posted_at FROM review_findings ORDER BY posted_at")
                .fetch_all(&pool)
                .await?;
        assert_eq!(feedback, remaining);
        assert_eq!(findings, remaining);
        assert_eq!(
            remaining,
            if dry {
                vec![1, 4_102_444_800]
            } else {
                vec![4_102_444_800]
            }
        );
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test setup errors propagate separately"
)]
async fn t6_history_purge_memory_ignores_sibling_file() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("findings.db");
    ar_index::SqliteFindingStore::open(&path).await?;
    let pool = sqlx::SqlitePool::connect(path.to_str().ok_or("path")?).await?;
    sqlx::query("INSERT INTO review_runs VALUES ('github','o','r',1,1,'sha',1,0,0,0,0,0,0,0.1)")
        .execute(&pool)
        .await?;
    let output = Command::new(env!("CARGO_BIN_EXE_auto-review"))
        .current_dir(dir.path())
        .env_remove("AR_FINDINGS_DB")
        .env("AR_HISTORY_DB", ":memory: ")
        .args(["history", "purge", "--older-than-days", "90"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_runs")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test setup errors propagate separately"
)]
async fn t6_history_purge_respects_literal_paths() -> Result<(), Box<dyn Error>> {
    for explicit_findings in [false, true] {
        let dir = tempfile::tempdir()?;
        let mut pools = Vec::new();
        for name in [" archive", "archive"] {
            let folder = dir.path().join(name);
            fs::create_dir_all(&folder)?;
            let file = folder.join("findings.db");
            ar_index::SqliteFindingStore::open(&file).await?;
            let pool =
                sqlx::SqlitePool::connect_with(SqliteConnectOptions::new().filename(&file)).await?;
            sqlx::query(
                "INSERT INTO review_runs VALUES ('github','o','r',1,1,'sha',1,0,0,0,0,0,0,0.1)",
            )
            .execute(&pool)
            .await?;
            pools.push(pool);
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_auto-review"));
        cmd.current_dir(dir.path())
            .env_remove("AR_FINDINGS_DB")
            .env("AR_HISTORY_DB", "archive/history.db")
            .args([
                "history",
                "purge",
                "--older-than-days",
                "90",
                "--history-db",
                " archive/history.db",
            ]);
        if explicit_findings {
            cmd.args(["--findings-db", " archive/findings.db"]);
        }
        let output = cmd.output()?;
        assert!(output.status.success(), "{output:?}");
        for (pool, expected) in pools.into_iter().zip([0, 1]) {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_runs")
                .fetch_one(&pool)
                .await?;
            assert_eq!(count, expected, "explicit_findings={explicit_findings}");
        }
        assert!(dir.path().join(" archive/history.db").exists());
        assert!(!dir.path().join("archive/history.db").exists());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test setup errors propagate separately"
)]
async fn t6_history_purge_rejects_invalid_override() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("findings.db");
    ar_index::SqliteFindingStore::open(&path).await?;
    let pool = sqlx::SqlitePool::connect(path.to_str().ok_or("path")?).await?;
    sqlx::query("INSERT INTO review_runs VALUES ('github','o','r',1,1,'sha',1,0,0,0,0,0,0,0.1)")
        .execute(&pool)
        .await?;
    let output = Command::new(env!("CARGO_BIN_EXE_auto-review"))
        .current_dir(dir.path())
        .env("AR_HISTORY_DB", "history.db")
        .env("AR_FINDINGS_DB", OsStr::from_bytes(b"other-\xff.db"))
        .args(["history", "purge", "--older-than-days", "90"])
        .output()?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM review_runs")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8(output.stderr)?.contains("AR_FINDINGS_DB"));
    Ok(())
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test setup errors propagate separately"
)]
fn t6_gateway_rejects_invalid_findings_override() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;
    use std::net::TcpListener;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir()?;
    // If validation regresses, stop startup at bind instead of serving forever.
    let reserved = TcpListener::bind("127.0.0.1:0")?;
    let output = Command::new(env!("CARGO_BIN_EXE_auto-review"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("AR_GATEWAY_BIND", reserved.local_addr()?.to_string())
        .env("WEBHOOK_SECRET", "fixture")
        .env("FORGEJO_BASE_URL", "http://127.0.0.1:1234")
        .env("AR_FORGEJO_TOKEN", "fixture")
        .env("LLM_BASE_URL", "http://127.0.0.1:1234")
        .env("LLM_REASONING_MODEL", "fixture")
        .env("AR_HISTORY_DB", dir.path().join("history.db"))
        .env("AR_FINDINGS_DB", OsStr::from_bytes(b"private-\xff.db"))
        .args(["gateway", "--bare"])
        .output()?;
    assert!(!dir.path().join("findings.db").exists(), "{output:?}");
    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("AR_FINDINGS_DB"), "{error}");
    assert!(!error.contains("private-"));
    Ok(())
}
