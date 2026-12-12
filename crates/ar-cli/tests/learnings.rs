//! Operator migrations through the installed command interface, with isolated stores.
#![cfg(test)]
use tokio::process::Command as AsyncCommand;

use core::error::Error;
use std::path::Path;
use std::process::{Command, Output};

/// Test steps propagate database and process failures.
type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// Run a command against only this test's database.
fn run(db: &Path, args: &[&str]) -> TestResult<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_auto-review"))
        .env("AR_LEARNINGS_DB", db)
        .arg("learnings")
        .args(args)
        .output()?)
}

/// Capture successful output with CLI errors visible on failure.
#[expect(
    clippy::panic_in_result_fn,
    reason = "this test helper asserts process success while propagating I/O errors"
)]
fn success(db: &Path, args: &[&str]) -> TestResult<String> {
    let output = run(db, args)?;
    assert!(output.status.success(), "{output:?}");
    Ok(String::from_utf8(output.stdout)?)
}

/// Populate the real schema with legacy, malformed and scoped rows.
async fn fixture(db: &Path) -> TestResult {
    ar_index::SqliteLearningsStore::open(db).await?;
    let pool = sqlx::SqlitePool::connect(db.to_str().ok_or("non-UTF8 path")?).await?;
    sqlx::query(
        "INSERT INTO learnings (text,source,embedding,created_at,repo,origin_pr) VALUES
         ('first','chat',X'0000803F',12,NULL,42),
         ('second','chat',X'',13,NULL,NULL),
         ('third','chat',X'',14,'broken',NULL),
         ('fourth','chat',X'',15,'existing/repo',7)",
    )
    .execute(&pool)
    .await?;
    pool.close().await;
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn list_labels_unscoped_rows() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("learnings.db");
    fixture(&db).await?;
    let table = success(&db, &["list", "--unscoped"])?;
    assert_eq!(table.matches("repo=unscoped").count(), 3, "{table}");
    assert!(table.contains("pr=42"));
    let json = success(&db, &["list", "--unscoped", "--json"])?;
    let rows = json
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .all(|row| row.get("repo").is_some_and(serde_json::Value::is_null)));
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn assign_one_then_adopt_remaining_unscoped_rows() -> TestResult {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("learnings.db");
    fixture(&db).await?;
    success(&db, &["assign", "--id", "1", "--repo", "Acme/One"])?;
    let refused = run(&db, &["assign", "--id", "1", "--repo", "acme/two"])?;
    assert!(!refused.status.success());
    assert!(String::from_utf8(refused.stderr)?.contains("--force"));
    let bulk = ["assign", "--all-unscoped", "--repo", "acme/two"];
    success(&db, &bulk)?;
    success(&db, &bulk)?;
    let json = success(&db, &["list", "--repo", "acme/one", "--json"])?;
    let row: serde_json::Value = serde_json::from_str(&json)?;
    assert_eq!(
        row.get("origin_pr").and_then(serde_json::Value::as_u64),
        Some(42)
    );
    assert_eq!(
        row.get("embedding_dim").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        row.get("text").and_then(serde_json::Value::as_str),
        Some("first")
    );
    assert_eq!(
        row.get("repo").and_then(serde_json::Value::as_str),
        Some("acme/one")
    );
    let table = success(&db, &["list"])?;
    assert_eq!(table.matches("repo=acme/two").count(), 2);
    assert!(table.contains("repo=existing/repo"));
    success(
        &db,
        &["assign", "--id", "1", "--repo", "acme/two", "--force"],
    )?;
    assert_eq!(
        success(&db, &["list", "--repo", "acme/two", "--json"])?
            .lines()
            .count(),
        3
    );
    for args in [
        &["assign", "--id", "99", "--repo", "a/b", "--force"][..],
        &["assign", "--repo", "a/b"],
        &["assign", "--id", "1", "--all-unscoped", "--repo", "a/b"],
        &["assign", "--all-unscoped", "--force", "--repo", "a/b"],
        &["assign", "--all-unscoped", "--repo", "invalid"],
    ] {
        assert!(!run(&db, args)?.status.success(), "{args:?}");
    }
    Ok(())
}

/// Direct the SDK exclusively to the loopback mock.
async fn dynamo(server: &wiremock::MockServer, args: &[&str]) -> TestResult<Output> {
    Ok(AsyncCommand::new(env!("CARGO_BIN_EXE_auto-review"))
        .env_clear()
        .env("AWS_ENDPOINT_URL_DYNAMODB", server.uri())
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "fixture")
        .env("AWS_SECRET_ACCESS_KEY", "fixture")
        .arg("learnings")
        .args(args)
        .args(["--learnings-dynamodb-table", "local-learnings"])
        .output()
        .await?)
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn dynamo_adopts_only_unscoped_items_across_pages() -> TestResult {
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let cursor = json!({"pk":{"S":"learning#1"}});
    let legacy = json!({"pk":{"S":"learning#2"},"id":{"N":"2"},"text":{"S":"remember"},
        "source":{"S":"chat"},"created_at":{"N":"8"},"embedding":{"B":""}});
    let correction = json!({"pk":{"S":"learning#1"},"id":{"N":"1"},"text":{"S":"Repository a/b only. Rule"},
        "source":{"S":"chat"},"created_at":{"N":"8"},"embedding":{"B":""}});
    Mock::given(header("x-amz-target", "DynamoDB_20120810.Scan"))
        .and(body_partial_json(json!({"ExclusiveStartKey":cursor})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Items":[legacy]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", "DynamoDB_20120810.Scan"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"Items":[correction],"LastEvaluatedKey":cursor})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", "DynamoDB_20120810.GetItem"))
        .and(body_partial_json(json!({"Key":{"pk":{"S":"learning#2"}}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Item":legacy})))
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", "DynamoDB_20120810.UpdateItem"))
        .and(body_partial_json(json!({"Key":{"pk":{"S":"learning#2"}},
            "ExpressionAttributeValues":{":repo":{"S":"owner/project"}}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let output = dynamo(
        &server,
        &["assign", "--all-unscoped", "--repo", "Owner/Project"],
    )
    .await?;
    assert!(output.status.success(), "{output:?}");
    let requests = server
        .received_requests()
        .await
        .ok_or("recording disabled")?;
    for scan in requests.iter().take(2) {
        let page: serde_json::Value = serde_json::from_slice(&scan.body)?;
        assert_eq!(page.get("ConsistentRead"), Some(&json!(true)));
    }
    let update: serde_json::Value =
        serde_json::from_slice(&requests.last().ok_or("no update")?.body)?;
    let condition = update
        .get("ConditionExpression")
        .ok_or("missing condition")?
        .as_str()
        .ok_or("no condition")?;
    assert!(condition.contains("attribute_not_exists(repo)"));
    assert!(condition.contains("attribute_exists(pk)"));
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn chat_cannot_forget_a_learning_reassigned_after_read() -> TestResult {
    use ar_index::{DynamoDbLearningsStore, LearningsError, LearningsStore as _, RepoScope};
    use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let item = json!({"pk":{"S":"learning#1"},"id":{"N":"1"},"text":{"S":"remember"},
        "repo":{"S":"a/b"},"source":{"S":"chat"},"created_at":{"N":"8"},"embedding":{"B":""}});
    Mock::given(header("x-amz-target", "DynamoDB_20120810.GetItem"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Item":item})))
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", "DynamoDB_20120810.DeleteItem"))
        .and(body_partial_json(
            json!({"ExpressionAttributeValues":{":old":{"S":"a/b"}},
            "ConditionExpression":"attribute_exists(pk) AND #text = :text AND repo = :old"}),
        ))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"__type":"ConditionalCheckFailedException"})),
        )
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", "DynamoDB_20120810.DeleteItem"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Attributes":item})))
        .mount(&server)
        .await;
    let config = aws_sdk_dynamodb::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .credentials_provider(Credentials::new(
            "fixture", "fixture", None, None, "fixture",
        ))
        .region(Region::new("us-east-1"))
        .endpoint_url(server.uri())
        .build();
    let store = DynamoDbLearningsStore::new(
        aws_sdk_dynamodb::Client::from_conf(config),
        "local-learnings",
    );
    let result = store.remove(1, Some(&RepoScope::new("a", "b"))).await;
    assert!(
        matches!(result, Err(LearningsError::NotFound(1))),
        "{result:?}"
    );
    Ok(())
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "test assertions fail the test while setup errors propagate"
)]
#[tokio::test]
async fn dynamo_requires_force_to_move_an_existing_assignment() -> TestResult {
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let key = json!({"pk":{"S":"learning#3"}});
    let item = json!({"pk":{"S":"learning#3"},"id":{"N":"3"},"text":{"S":"rule"},
        "repo":{"S":"old/project"},"source":{"S":"chat"},"created_at":{"N":"8"},"embedding":{"B":""}});
    Mock::given(header("x-amz-target", "DynamoDB_20120810.GetItem"))
        .and(body_partial_json(json!({"Key":key,"ConsistentRead":true})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Item":item})))
        .expect(2)
        .mount(&server)
        .await;
    let refused = dynamo(&server, &["assign", "--id", "3", "--repo", "new/project"]).await?;
    assert!(!refused.status.success());
    assert!(String::from_utf8(refused.stderr)?.contains("--force"));
    assert_eq!(
        server
            .received_requests()
            .await
            .ok_or("recording disabled")?
            .len(),
        1
    );

    Mock::given(header("x-amz-target", "DynamoDB_20120810.UpdateItem"))
        .and(body_partial_json(json!({"Key":key,"UpdateExpression":"SET repo = :repo",
            "ConditionExpression":"attribute_exists(pk) AND #text = :text AND repo = :old",
            "ExpressionAttributeValues":{":repo":{"S":"new/project"},":old":{"S":"old/project"},":text":{"S":"rule"}}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let forced = dynamo(
        &server,
        &["assign", "--id", "3", "--repo", "new/project", "--force"],
    )
    .await?;
    assert!(forced.status.success(), "{forced:?}");
    Ok(())
}
