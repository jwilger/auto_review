//! Reconstruct the latest bot review and clear a superseded change request.
use ar_forge::{HostError, PullReviewSummary, ReviewHost};

/// Suffix generated on the first verdict line, before any review narrative.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) const FAILED_METADATA: &str = " The pre-merge PR metadata check also requires changes.";

/// The latest decision by the configured bot, or latest comment if no decision exists.
#[derive(Debug)]
#[non_exhaustive]
pub struct BotReviewState {
    /// Inline Error comments for chat's override summary.
    pub error_findings: Vec<String>,
    /// Host-normalized review state.
    pub event: String,
    /// Includes file-level blockers in the review summary.
    pub has_error_findings: bool,
    /// The review reports a failed PR metadata check.
    pub metadata_failed: bool,
    /// Host review identifier.
    pub review_id: u64,
}

/// Whether the host accepted a dismissal.
#[derive(Debug, PartialEq, Eq)]
pub enum Cleared {
    /// The bot's latest change request was dismissed.
    Dismissed,
    /// The assessed change request is no longer the latest blocking decision.
    Unchanged,
}

/// Only an explicitly refused dismissal of a confirmed request permits a clearing approval.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) enum DismissFailure {
    /// The host explicitly denied dismissal.
    Refused(HostError),
    /// Could not confirm a prior request or the outcome of a write.
    Unconfirmed(HostError),
}

/// Lookup and dismissal errors are separate from review submission.
pub type DismissError = HostError;

/// Dismiss only a superseded change request by the trusted bot login.
/// Pass the review ID assessed for this run. A later bot decision invalidates it.
///
/// # Errors
///
/// Lookup or dismissal can fail independently of review submission. The
/// caller decides how to handle refusal without failing the new review.
#[inline]
pub async fn clear_stale_change_request(
    host: &dyn ReviewHost,
    owner: &str,
    repo: &str,
    pr: u64,
    assessed_review_id: u64,
    head_sha: &str,
) -> Result<Cleared, DismissError> {
    try_dismiss(host, owner, repo, pr, assessed_review_id, head_sha)
        .await
        .map_err(|failure| match failure {
            DismissFailure::Unconfirmed(error) | DismissFailure::Refused(error) => error,
        })
}

/// Distinguish lookup failures from an attempted dismissal.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) async fn try_dismiss(
    host: &dyn ReviewHost,
    owner: &str,
    repo: &str,
    pr: u64,
    assessed_review_id: u64,
    head_sha: &str,
) -> Result<Cleared, DismissFailure> {
    let bot_login = host
        .bot_login()
        .await
        .inspect_err(|_| {
            tracing::warn!(
                owner,
                repo,
                pr,
                "could not identify bot for review dismissal"
            );
        })
        .map_err(DismissFailure::Unconfirmed)?;
    let reviews = host
        .list_pull_reviews_for_update(owner, repo, pr)
        .await
        .inspect_err(|_| {
            tracing::warn!(owner, repo, pr, "could not look up stale change request");
        })
        .map_err(DismissFailure::Unconfirmed)?;
    let Some(review) = latest_bot_review(reviews, &bot_login) else {
        return Ok(Cleared::Unchanged);
    };
    if review.id != assessed_review_id || !review.state.eq_ignore_ascii_case("REQUEST_CHANGES") {
        return Ok(Cleared::Unchanged);
    }
    let message = format!("Superseded by review of {head_sha}.");
    host.dismiss_review(owner, repo, pr, review.id, &message)
        .await
        .inspect_err(|_| {
            tracing::warn!(
                owner,
                repo,
                pr,
                review_id = review.id,
                "could not dismiss stale change request"
            );
        })
        .map_err(|error| {
            if error.dismissal_refused() {
                DismissFailure::Refused(error)
            } else {
                DismissFailure::Unconfirmed(error)
            }
        })?;
    Ok(Cleared::Dismissed)
}

/// Match before ordering. A later human review does not supersede the bot's.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn latest_bot_review(
    reviews: Vec<PullReviewSummary>,
    bot_login: &str,
) -> Option<PullReviewSummary> {
    if bot_login.trim().is_empty() {
        return None;
    }
    let mut latest = reviews
        .into_iter()
        .filter(|candidate| candidate.user.login.eq_ignore_ascii_case(bot_login))
        // A comment, draft or review request does not withdraw a submitted decision.
        .max_by_key(|candidate| {
            let decision = !candidate.state.eq_ignore_ascii_case("COMMENT")
                && !candidate.state.eq_ignore_ascii_case("PENDING")
                && !candidate.state.eq_ignore_ascii_case("REQUEST_REVIEW");
            (decision, candidate.id)
        });
    if let Some(review) = latest.as_mut().filter(|review| review.dismissed) {
        review.state = "DISMISSED".into();
    }
    latest
}

/// Read the latest bot review and its outstanding errors. If comment lookup
/// fails, keep the block and never infer a metadata-only failure.
///
/// # Errors
///
/// Returns the host error if the reviews could not be listed.
#[inline]
pub async fn latest_bot_review_state(
    host: &dyn ReviewHost,
    owner: &str,
    repo: &str,
    pr: u64,
    bot_login: &str,
) -> Result<Option<BotReviewState>, HostError> {
    let Some(review) = latest_bot_review(host.list_pull_reviews(owner, repo, pr).await?, bot_login)
    else {
        return Ok(None);
    };
    let blocking = review.state.eq_ignore_ascii_case("REQUEST_CHANGES");
    let comments = if blocking && review.comments_count != Some(0) {
        host.list_pull_review_comments(owner, repo, pr, review.id)
            .await
    } else {
        Ok(Vec::new())
    };
    let unavailable = comments.is_err();
    let error_findings: Vec<_> = comments
        .unwrap_or_default()
        .into_iter()
        .map(|comment| comment.body)
        .filter(|body| body.contains("Error:"))
        .collect();
    // The first line also counts file-level errors and GitHub's folded inline findings.
    let summary =
        review.body.lines().next().and_then(|line| {
            line.strip_prefix("**Changes requested** \u{2014} Blocking findings: ")
        });
    let summary_errors = summary
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(count, _)| count.parse::<usize>().is_ok_and(|n| n > 0));
    Ok(Some(BotReviewState {
        review_id: review.id,
        event: review.state,
        has_error_findings: blocking
            && (unavailable || summary_errors || !error_findings.is_empty()),
        metadata_failed: blocking && summary.is_some_and(|line| line.ends_with(FAILED_METADATA)),
        error_findings,
    }))
}

#[cfg(test)]
#[expect(
    clippy::default_numeric_fallback,
    reason = "mock JSON ids are untyped wire values"
)]
mod tests {
    use super::{clear_stale_change_request, latest_bot_review_state, Cleared};
    use ar_forgejo::Client;
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const REVIEWS: &str = "/api/v1/repos/o/r/pulls/7/reviews";
    const SHA: &str = "abc123";

    #[expect(
        clippy::expect_used,
        reason = "fixture URL is a valid local mock server"
    )]
    async fn fixture(reviews: Value) -> (MockServer, Client) {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "test").expect("client");
        let total = reviews.as_array().expect("array").len().to_string();
        Mock::given(method("GET"))
            .and(path(REVIEWS))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-total-count", total.as_str())
                    .set_body_json(reviews),
            )
            .mount(&server)
            .await;
        (server, client)
    }

    async fn identity(server: &MockServer, login: &str) {
        Mock::given(method("GET"))
            .and(path("/api/v1/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"login":login})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "require a bot review from this fixture")]
    async fn identifies_inline_and_metadata_failures() {
        let (server,client)=fixture(json!([
          {"id":6,"user":{"login":"BOT"},"state":"COMMENT"},
          {"id":5,"user":{"login":"BOT"},"state":"REQUEST_CHANGES","body":"**Changes requested** \u{2014} Blocking findings: 1. Non-blocking findings: 1. The pre-merge PR metadata check also requires changes.\n\n## Pre-merge checks\n\n- PR metadata quality: failed\n- Rationale: missing"},
          {"id":8,"user":{"login":"alice"},"state":"APPROVED","body":null}
        ])).await;
        Mock::given(method("GET"))
            .and(path(format!("{REVIEWS}/5/comments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
               {"id":1,"body":"**Error:** broken"},
               {"id":2,"body":"**Warning:** unused"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let state = latest_bot_review_state(&client, "o", "r", 7, "bot")
            .await
            .expect("read")
            .expect("review");
        assert_eq!(state.review_id, 5);
        assert_eq!(state.event, "REQUEST_CHANGES");
        assert!(state.has_error_findings);
        assert!(state.metadata_failed);
        assert_eq!(state.error_findings, ["**Error:** broken"]);
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "require a bot review from this fixture")]
    async fn counts_file_level_errors_without_inline_comments() {
        let (_server,client)=fixture(json!([
          {"id":5,"user":{"login":"bot"},"state":"REQUEST_CHANGES","body":"**Changes requested** \u{2014} Blocking findings: 1. Non-blocking findings: 0.\n\nExample:\n```\n## Pre-merge checks\n\n- PR metadata quality: failed\n```","comments_count":0}
        ])).await;
        let state = latest_bot_review_state(&client, "o", "r", 7, "bot")
            .await
            .expect("read")
            .expect("review");
        assert!(state.has_error_findings);
        assert!(!state.metadata_failed);
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "assert the host's success and refusal at the helper boundary"
    )]
    async fn dismisses_only_latest_bot_request_and_returns_refusal() {
        for status in [200, 403] {
            let (server, client) = fixture(json!([
              {"id":55,"user":{"login":"Bot"},"state":"COMMENT"},
              {"id":56,"user":{"login":"Bot"},"state":"REQUEST_REVIEW"},
              {"id":99,"user":{"login":"alice"},"state":"REQUEST_CHANGES"},
              {"id":42,"user":{"login":"Bot"},"state":"REQUEST_CHANGES"},
              {"id":21,"user":{"login":"bot"},"state":"REQUEST_CHANGES"}
            ]))
            .await;
            identity(&server, "bot").await;
            Mock::given(method("POST"))
                .and(path(format!("{REVIEWS}/42/dismissals")))
                .and(body_json(
                    json!({"message":"Superseded by review of abc123."}),
                ))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let result = clear_stale_change_request(&client, "o", "r", 7, 42, SHA).await;
            if status == 403 {
                assert!(result.expect_err("refused").message().contains("403"));
            } else {
                assert_eq!(result, Ok(Cleared::Dismissed));
            }
        }
    }

    #[tokio::test]
    async fn newer_request_survives_a_stale_run() {
        let (server, client) = fixture(json!([
            {"id":1,"user":{"login":"bot"},"state":"REQUEST_CHANGES"},
            {"id":2,"user":{"login":"bot"},"state":"REQUEST_CHANGES"}
        ]))
        .await;
        identity(&server, "bot").await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        assert_eq!(
            clear_stale_change_request(&client, "o", "r", 7, 1, SHA).await,
            Ok(Cleared::Unchanged)
        );
    }

    #[tokio::test]
    async fn skips_nonblocking_dismissed_and_unidentified_reviews() {
        for (event, dismissed, login) in [
            ("APPROVED", false, "bot"),
            ("DISMISSED", false, "bot"),
            ("REQUEST_CHANGES", true, "bot"),
            ("REQUEST_CHANGES", false, ""),
        ] {
            let (server, client) = fixture(json!([
              {"id":1,"user":{"login":"bot"},"state":"REQUEST_CHANGES"},
              {"id":2,"user":{"login":login},"state":event,"dismissed":dismissed}
            ]))
            .await;
            identity(&server, login).await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;
            assert_eq!(
                clear_stale_change_request(&client, "o", "r", 7, 1, SHA).await,
                Ok(Cleared::Unchanged)
            );
        }
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "fixture URL is local")]
    async fn short_first_page_cannot_hide_a_newer_approval() {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "test").expect("client");
        for (page, event) in [(1, "REQUEST_CHANGES"), (2, "APPROVED")] {
            let links = if page == 1 {
                r#"<https://example.org/reviews?page=2>; rel="next", <https://example.org/reviews?page=2>; rel="last""#
            } else {
                r#"<https://example.org/reviews?page=2>; rel="last""#
            };
            Mock::given(method("GET"))
                .and(path(REVIEWS))
                .and(query_param("page", page.to_string()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("x-total-count", "2")
                        .insert_header("Link", links)
                        .set_body_json(json!([{"id":page,"user":{"login":"bot"},"state":event}])),
                )
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/v1/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"login":"bot"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        assert_eq!(
            clear_stale_change_request(&client, "o", "r", 7, 1, SHA).await,
            Ok(Cleared::Unchanged)
        );
    }

    #[tokio::test]
    async fn unknown_identity_prevents_dismissal() {
        let (server, client) =
            fixture(json!([{"id":5,"user":{"login":"alice"},"state":"REQUEST_CHANGES"}])).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        assert!(
            matches!(clear_stale_change_request(&client,"o","r",7,5,SHA).await,Err(error) if error.message().contains("404"))
        );
    }
}
