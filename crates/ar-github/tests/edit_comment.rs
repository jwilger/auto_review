//! Comment editing and review dismissal through both GitHub `ReviewHost` implementations.
//!
//! GitHub edits top-level issue/PR comments through
//! `issues/comments/{id}` and inline review comments through
//! `pulls/comments/{id}`.

use ar_forge::ReviewHost as _;
use ar_github::{AppReviewHost, Client, GitHubAppJwt, InstallationReviewHost};
use core::error::Error;
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ISSUE_PATH: &str = "/repos/o/r/issues/comments/41";
const REVIEW_PATH: &str = "/repos/o/r/pulls/comments/52";

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The test RSA key, read from the PEM block embedded in `app_jwt.rs`.
fn test_private_key() -> TestResult<String> {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    let source = include_str!("app_jwt.rs");
    let (_, after_begin) = source.split_once(BEGIN).ok_or("key start")?;
    let (key_body, _) = after_begin.split_once(END).ok_or("key end")?;
    Ok(format!("{BEGIN}{key_body}{END}"))
}

fn installation_host(github: &MockServer) -> TestResult<InstallationReviewHost> {
    let client = Client::new(&github.uri(), "app-jwt")?;
    Ok(InstallationReviewHost::new(client, "installation-token"))
}

/// Mock the installation lookup and token exchange the same way the
/// existing `AppReviewHost` tests do, then build the host.
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked GitHub payload; type suffixes would edit the fixture without changing the bytes sent"
)]
async fn app_host(github: &MockServer) -> TestResult<AppReviewHost> {
    Mock::given(method("GET"))
        .and(path("/repos/o/r/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 42})))
        .mount(github)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "ghs_installation",
            "expires_at": "2099-01-01T00:00:00Z"
        })))
        .mount(github)
        .await;
    let signer = GitHubAppJwt::from_rsa_pem(12345, test_private_key()?.as_bytes())?;
    Ok(AppReviewHost::new(Client::with_app_signer(
        &github.uri(),
        signer,
    )?))
}

#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked GitHub payload; type suffixes would edit the fixture without changing the bytes sent"
)]
async fn mount_edit(github: &MockServer, route: &str, token: &str, body: &str) {
    Mock::given(method("PATCH"))
        .and(path(route))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .and(body_json(json!({"body": body})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 1, "body": body})))
        .expect(1)
        .mount(github)
        .await;
}

async fn mount_long_error(github: &MockServer, route: &str, status: u16) {
    Mock::given(method("PATCH"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_string("e".repeat(5000)))
        .expect(1)
        .mount(github)
        .await;
}

fn assert_capped(err: &ar_forge::HostError, status: u16) {
    let message = err.message();
    assert!(message.contains(&status.to_string()), "{message}");
    assert!(message.contains("[truncated]"), "{message}");
    assert!(
        message.len() < 1200,
        "body not capped: {} bytes",
        message.len()
    );
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn installation_host_edit_issue_comment_patches_issues_comments() -> TestResult {
    let github = MockServer::start().await;
    mount_edit(&github, ISSUE_PATH, "installation-token", "summary v2").await;
    let host = installation_host(&github)?;

    host.edit_issue_comment("o", "r", 41, "summary v2").await?;
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn installation_host_edit_review_comment_patches_pulls_comments() -> TestResult {
    let github = MockServer::start().await;
    mount_edit(&github, REVIEW_PATH, "installation-token", "addressed").await;
    let host = installation_host(&github)?;

    host.edit_review_comment("o", "r", 52, "addressed").await?;
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn installation_host_edit_issue_comment_caps_error_body() -> TestResult {
    let github = MockServer::start().await;
    mount_long_error(&github, ISSUE_PATH, 403).await;
    let host = installation_host(&github)?;

    let err = host
        .edit_issue_comment("o", "r", 41, "x")
        .await
        .err()
        .ok_or("403")?;
    assert_capped(&err, 403);
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn installation_host_edit_review_comment_caps_error_body() -> TestResult {
    let github = MockServer::start().await;
    mount_long_error(&github, REVIEW_PATH, 422).await;
    let host = installation_host(&github)?;

    let err = host
        .edit_review_comment("o", "r", 52, "x")
        .await
        .err()
        .ok_or("422")?;
    assert_capped(&err, 422);
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn app_host_edit_issue_comment_patches_issues_comments() -> TestResult {
    let github = MockServer::start().await;
    mount_edit(&github, ISSUE_PATH, "ghs_installation", "summary v2").await;
    let host = app_host(&github).await?;

    host.edit_issue_comment("o", "r", 41, "summary v2").await?;
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn app_host_edit_review_comment_patches_pulls_comments() -> TestResult {
    let github = MockServer::start().await;
    mount_edit(&github, REVIEW_PATH, "ghs_installation", "addressed").await;
    let host = app_host(&github).await?;

    host.edit_review_comment("o", "r", 52, "addressed").await?;
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn app_host_edit_issue_comment_caps_error_body() -> TestResult {
    let github = MockServer::start().await;
    mount_long_error(&github, ISSUE_PATH, 404).await;
    let host = app_host(&github).await?;

    let err = host
        .edit_issue_comment("o", "r", 41, "x")
        .await
        .err()
        .ok_or("404")?;
    assert_capped(&err, 404);
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn app_host_edit_review_comment_caps_error_body() -> TestResult {
    let github = MockServer::start().await;
    mount_long_error(&github, REVIEW_PATH, 403).await;
    let host = app_host(&github).await?;

    let err = host
        .edit_review_comment("o", "r", 52, "x")
        .await
        .err()
        .ok_or("403")?;
    assert_capped(&err, 403);
    Ok(())
}

#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
#[tokio::test]
async fn dismiss_review_uses_installation_tokens_and_caps_errors() -> TestResult {
    let github = MockServer::start().await;
    let responses: [(&str, u16); 2] = [("installation-token", 200), ("ghs_installation", 403)];
    for (token, status) in responses {
        Mock::given(method("PUT"))
            .and(path("/repos/o/r/pulls/7/reviews/42/dismissals"))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .and(body_json(json!({"message": "fixed"})))
            .respond_with(ResponseTemplate::new(status).set_body_string("e".repeat(5000)))
            .expect(1)
            .mount(&github)
            .await;
    }
    installation_host(&github)?
        .dismiss_review("o", "r", 7, 42, "fixed")
        .await?;
    let err = app_host(&github)
        .await?
        .dismiss_review("o", "r", 7, 42, "fixed")
        .await
        .err()
        .ok_or("403")?;
    if err.dismissal_refused() {
        return Err("truncated response cannot confirm refusal".into());
    }
    assert_capped(&err, 403);
    Ok(())
}

#[expect(clippy::tests_outside_test_module, reason = "integration test")]
#[tokio::test]
async fn dismiss_review_preserves_status_on_interrupted_body() -> TestResult {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;
    let statuses: [u16; 2] = [200, 403];
    for status in statuses {
        let server = TcpListener::bind("127.0.0.1:0").await?;
        let client = Client::new(&format!("http://{}", server.local_addr()?), "app-jwt")?;
        let host = InstallationReviewHost::new(client, "installation-token");
        let serve = async {
            let (mut stream, _) = server.accept().await?;
            let mut request = Vec::new();
            BufReader::new(&mut stream)
                .read_until(b'}', &mut request)
                .await?;
            // A recognized denial can parse before the full HTTP body arrives.
            let denial = r#"{"message":"Resource not accessible by integration"}"#;
            let response =
                format!("HTTP/1.1 {status} Test\r\nContent-Length: 9999\r\n\r\n{denial}");
            stream.write_all(response.as_bytes()).await
        };
        let (written, result) = tokio::join!(serve, host.dismiss_review("o", "r", 7, 42, "fixed"));
        written?;
        if status == 200 {
            result?;
        } else {
            let refusal = result.err().ok_or("403")?;
            if refusal.dismissal_refused() {
                return Err("partial response cannot confirm refusal".into());
            }
            if !refusal.message().contains("403")
                || !refusal
                    .message()
                    .contains("Resource not accessible by integration")
            {
                return Err("interrupted response lost its status or prefix".into());
            }
        }
    }
    Ok(())
}

#[expect(clippy::tests_outside_test_module, reason = "integration test")]
#[tokio::test]
async fn dismissal_requires_a_confirmed_permission_refusal() -> TestResult {
    let github = MockServer::start().await;
    let host = installation_host(&github)?;
    for response in [
        ResponseTemplate::new(403),
        ResponseTemplate::new(403).set_body_json(json!({"message":"Forbidden"})),
        ResponseTemplate::new(403)
            .insert_header("retry-after", "10")
            .set_body_json(json!({"message":"Resource not accessible by integration"})),
        ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"),
        ResponseTemplate::new(403).set_body_string("secondary rate limit exceeded"),
        ResponseTemplate::new(429),
        ResponseTemplate::new(503),
    ] {
        let _mock = Mock::given(method("PUT"))
            .and(path("/repos/o/r/pulls/7/reviews/42/dismissals"))
            .respond_with(response)
            .expect(1)
            .mount_as_scoped(&github)
            .await;
        let error = host
            .dismiss_review("o", "r", 7, 42, "fixed")
            .await
            .err()
            .ok_or("expected a failure")?;
        if error.dismissal_refused() {
            return Err("unexpected refusal".into());
        }
    }
    Mock::given(method("PUT"))
        .and(path("/repos/o/r/pulls/7/reviews/42/dismissals"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"message":"Resource not accessible by integration"})),
        )
        .expect(1)
        .mount(&github)
        .await;
    let error = host
        .dismiss_review("o", "r", 7, 42, "fixed")
        .await
        .err()
        .ok_or("expected refusal")?;
    if !error.dismissal_refused() {
        return Err("permission denial was not recognized".into());
    }
    Ok(())
}
