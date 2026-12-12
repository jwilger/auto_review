extern crate alloc;

use alloc::sync::Arc;
use ar_chat::{parse_chat_command, ChatCommand, ChatContext, ChatHandler};
use ar_forgejo::Client as ForgejoClient;
use ar_index::{
    InMemoryLearningsStore, LearningSource, LearningsFilter, LearningsStore as _, RepoScope,
};
use ar_llm::{
    CompleteRequest, CompleteResponse, Error as LlmError, LlmProvider, ModelTier, ResponseFormat,
    Router,
};
use async_trait::async_trait;
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct ConstantEmbedder;

/// Cheap-tier stub that answers the handler's two structured calls by schema
/// name: `directed_intent` (what does the user want?) and `override_reason`
/// (did they explain why?). Anything else returns a generic freeform reply.
struct ScriptedCheapProvider {
    /// Reason returned to `override_reason`.
    explanation: &'static str,
    /// Whether `override_reason` reports an explanation.
    has_explanation: bool,
    /// Intent returned to `directed_intent`.
    intent: &'static str,
}

#[async_trait]
impl LlmProvider for ConstantEmbedder {
    #[expect(
        clippy::unimplemented,
        reason = "the tests never ask this fake for this capability; reaching it is a test failure"
    )]
    async fn complete(&self, _: CompleteRequest) -> Result<CompleteResponse, LlmError> {
        unimplemented!()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        Ok(texts.iter().map(|_| vec![0.5, 0.5]).collect())
    }
}

#[async_trait]
impl LlmProvider for ScriptedCheapProvider {
    async fn complete(&self, req: CompleteRequest) -> Result<CompleteResponse, LlmError> {
        let schema_name = match req.response_format {
            Some(ResponseFormat::JsonSchema {
                name,
                schema: _schema,
            }) => name,
            Some(ResponseFormat::Text) | None => String::new(),
        };
        let content = match schema_name.as_str() {
            "directed_intent" => format!(r#"{{"intent":"{}"}}"#, self.intent),
            "override_reason" => format!(
                r#"{{"has_explanation":{},"explanation":"{}"}}"#,
                self.has_explanation, self.explanation
            ),
            _ => "generic freeform reply".to_owned(),
        };
        Ok(CompleteResponse {
            content,
            input_tokens: 0,
            output_tokens: 0,
        })
    }

    #[expect(
        clippy::unimplemented,
        reason = "the tests never ask this fake for this capability; reaching it is a test failure"
    )]
    async fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        unimplemented!()
    }
}

fn quoted_metadata_failure_correction() -> &'static str {
    "\
@auto-review wrote in https://forge.example/alice/widgets/pulls/42#issuecomment-8125:\n\
> PR metadata quality: failed\n\
> The PR title and description are too vague.\n\
\n\
The title and body are adequate for this change; please accept them."
}

fn ctx_with(commenter: &'static str) -> ChatContext<'static> {
    ChatContext {
        pr_author_login: None,
        source_comment_id: None,
        owner: "alice",
        repo: "widgets",
        issue_number: 42,
        commenter_login: commenter,
        bot_login: "auto-review",
        reply_to_comment_id: None,
    }
}

fn ctx() -> ChatContext<'static> {
    ctx_with("carol")
}

/// Mount the standard open-PR GET. `title`/`body` let override tests assert the
/// marker is stamped onto them.
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
async fn mount_open_pr(server: &MockServer, title: &str, body: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 42,
            "state": "open",
            "title": title,
            "body": body,
            "draft": false,
            "user": {"login": "pr-author"},
            "head": {"ref": "topic", "sha": "deadbeef"},
            "base": {"ref": "main", "sha": "feedbeef"}
        })))
        .mount(server)
        .await;
}

async fn mount_thread_inventory_identity(server: &MockServer) {
    let bot_user_id: u64 = 42;
    for (endpoint, body) in [
        ("/api/v1/version", serde_json::json!({"version": "18.0.0"})),
        (
            "/api/v1/user",
            serde_json::json!({"id": bot_user_id, "login": "auto-review"}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
}

async fn mount_base_config(server: &MockServer, yaml: &'static str) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/alice/widgets/raw/.auto_review.yaml"))
        .and(query_param("ref", "main"))
        .respond_with(ResponseTemplate::new(200).set_body_string(yaml))
        .mount(server)
        .await;
}

#[expect(clippy::expect_used, reason = "fixture failures report their cause")]
async fn assert_chat_approval_denied(
    body: &str,
    commenter: &'static str,
    base_config: &'static str,
) {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let llm = Router::new()
        .with(ModelTier::Embedding, Arc::new(ConstantEmbedder))
        .with(
            ModelTier::Cheap,
            Arc::new(ScriptedCheapProvider {
                intent: "approval_request",
                has_explanation: true,
                explanation: "n/a",
            }),
        );

    mount_open_pr(&server, "fix: describe the change", "Improve parsing.").await;
    mount_thread_inventory_identity(&server).await;
    mount_base_config(&server, base_config).await;
    let reviews = "/api/v1/repos/alice/widgets/pulls/42/reviews";
    let comments = "/api/v1/repos/alice/widgets/issues/42/comments";
    Mock::given(method("GET"))
        .and(path(reviews))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    for endpoint in [reviews, comments] {
        let response_id: u64 = 99;
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": response_id})),
            )
            .mount(&server)
            .await;
    }

    ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    }
    .handle(ctx_with(commenter), parse_chat_command(body, "auto-review"))
    .await
    .expect("handle approval request");

    let received = server.received_requests().await.expect("requests");
    let reviews_posted = received
        .iter()
        .filter(|request| request.method.as_str() == "POST" && request.url.path() == reviews)
        .count();
    assert_eq!(
        reviews_posted, 0,
        "unlisted commenters cannot obtain a review"
    );

    let reply_request = received
        .iter()
        .find(|request| request.method.as_str() == "POST" && request.url.path() == comments)
        .expect("the handler should reply to the denied request");
    let reply_json: serde_json::Value = reply_request.body_json().expect("reply body JSON");
    let reply = reply_json
        .get("body")
        .and_then(serde_json::Value::as_str)
        .expect("chat reply text");
    for guidance in [
        "Only users listed under",
        "`override_approvers`",
        "`.auto_review.yaml`",
        "base branch",
    ] {
        assert!(reply.contains(guidance), "missing {guidance} in {reply}");
    }

    let stored = learnings.list(LearningsFilter::All).await.expect("list");
    assert_eq!(stored.len(), 1, "the correction should still be remembered");
    let feedback = body
        .lines()
        .last()
        .expect("the fixture contains user feedback")
        .trim_start_matches("@auto-review ");
    assert!(
        stored.iter().any(|learning| {
            learning.source == LearningSource::Chat
                && learning.repo == Some(RepoScope::new("alice", "widgets"))
                && learning.origin_pr == Some(42)
                && learning.text.ends_with(feedback)
        }),
        "the saved learning should retain the correction and its chat provenance"
    );
}

#[tokio::test]
#[expect(clippy::tests_outside_test_module, reason = "integration test crate")]
async fn unlisted_pr_author_cannot_obtain_freeform_approval() {
    assert_chat_approval_denied(
        "@auto-review Please approve this change.",
        "pr-author",
        "override_approvers:\n  - carol\n",
    )
    .await;
}

#[tokio::test]
#[expect(clippy::tests_outside_test_module, reason = "integration test crate")]
async fn empty_base_allow_list_denies_quote_reply_approval() {
    assert_chat_approval_denied(
        quoted_metadata_failure_correction(),
        "carol",
        "override_approvers: []\n",
    )
    .await;
}

/// Mount a metadata-only block, with no inline threads that need resolution.
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
async fn mount_metadata_block(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).insert_header("x-total-count", "1").set_body_json(serde_json::json!([
            {"id": 5, "comments_count": 0, "state": "REQUEST_CHANGES", "user": {"login": "auto-review"}}
        ])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/api/v1/repos/alice/widgets/pulls/42/reviews/5/comments",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(server)
        .await;
}

#[test]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
fn forgejo_quote_of_metadata_failure_with_user_correction_routes_to_review_correction() {
    assert_eq!(
        parse_chat_command(quoted_metadata_failure_correction(), "auto-review"),
        ChatCommand::ReviewCorrection(
            "The title and body are adequate for this change; please accept them.".into()
        )
    );
}

#[tokio::test]
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
#[expect(
    clippy::expect_used,
    reason = "a failed setup, request or decode step should fail this test at the named step; the asserted values stay as written"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
async fn directed_approval_with_unconfirmed_thread_state_does_not_approve() {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let llm = Router::new().with(
        ModelTier::Cheap,
        Arc::new(ScriptedCheapProvider {
            intent: "approval_request",
            has_explanation: true,
            explanation: "n/a",
        }),
    );
    mount_open_pr(&server, "fix: a thing", "Because reasons.").await;
    mount_base_config(&server, "override_approvers:\n  - carol\n").await;
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 99})))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 99})))
        .mount(&server)
        .await;
    ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    }
    .handle(
        ctx(),
        ChatCommand::ReviewCorrection("Please approve.".into()),
    )
    .await
    .expect("ok");
    server.verify().await;
}

#[tokio::test]
#[expect(
    clippy::default_numeric_fallback,
    reason = "untyped JSON fixture numbers"
)]
#[expect(clippy::expect_used, reason = "fixture failures report their cause")]
#[expect(clippy::indexing_slicing, reason = "index follows a length assertion")]
#[expect(clippy::tests_outside_test_module, reason = "integration test crate")]
async fn directed_approval_with_nothing_outstanding_approves_and_stores_learning() {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let cheap = Arc::new(ScriptedCheapProvider {
        intent: "approval_request",
        has_explanation: true,
        explanation: "n/a",
    });
    let llm = Router::new()
        .with(ModelTier::Embedding, Arc::new(ConstantEmbedder))
        .with(ModelTier::Cheap, cheap);

    mount_open_pr(&server, "fix: a thing", "Because reasons.").await;
    mount_base_config(&server, "override_approvers:\n  - pr-author\n").await;
    mount_thread_inventory_identity(&server).await;
    // No blocking bot review -> nothing to override.
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42/reviews"))
        .and(body_partial_json(serde_json::json!({
            "commit_id": "deadbeef",
            "event": "APPROVED"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 99})))
        .mount(&server)
        .await;

    let handler = ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    };
    handler
        .handle(
            ctx_with("pr-author"),
            ChatCommand::ReviewCorrection("Looks good, please approve.".into()),
        )
        .await
        .expect("ok");

    let stored = learnings.list(LearningsFilter::All).await.expect("list");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].source, LearningSource::Chat);
    assert_eq!(stored[0].repo, Some(RepoScope::new("alice", "widgets")));
    assert_eq!(stored[0].origin_pr, Some(42));
    assert!(
        !stored[0].text.starts_with("Repository "),
        "scope lives in the repo field, not a text prefix: {}",
        stored[0].text
    );
    assert!(!stored[0].text.contains("Repository alice/widgets only."));
    assert!(stored[0]
        .text
        .starts_with("Review correction from PR feedback: "));
    assert!(stored[0]
        .text
        .ends_with("User feedback: Looks good, please approve."));

    let received = server.received_requests().await.expect("requests");
    let approvals = received
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/pulls/42/reviews"
        })
        .count();
    assert_eq!(approvals, 1, "must approve when nothing is outstanding");
}

#[tokio::test]
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
#[expect(
    clippy::expect_used,
    reason = "a failed setup, request or decode step should fail this test at the named step; the asserted values stay as written"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
async fn metadata_override_by_authorized_user_with_reason_approves_and_stamps_marker() {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let cheap = Arc::new(ScriptedCheapProvider {
        intent: "approval_request",
        has_explanation: true,
        explanation: "Release PRs use terse titles by convention here.",
    });
    let llm = Router::new()
        .with(ModelTier::Embedding, Arc::new(ConstantEmbedder))
        .with(ModelTier::Cheap, cheap);

    mount_open_pr(&server, "chore(release): v0.8.1", "chore(release): v0.8.1").await;
    mount_thread_inventory_identity(&server).await;
    mount_metadata_block(&server).await;
    // carol is on the allow-list.
    mount_base_config(&server, "override_approvers:\n  - carol\n").await;
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42/reviews"))
        .and(body_partial_json(
            serde_json::json!({ "event": "APPROVED" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 199})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/v1/repos/alice/widgets/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"number": 42})))
        .mount(&server)
        .await;

    let handler = ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    };
    handler
        .handle(
            ctx_with("carol"),
            ChatCommand::ReviewCorrection(
                "This is a release PR, the terse body is expected; please approve.".into(),
            ),
        )
        .await
        .expect("ok");

    let received = server.received_requests().await.expect("requests");
    let approvals = received
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/pulls/42/reviews"
        })
        .count();
    assert_eq!(approvals, 1, "authorized override with reason must approve");

    let patch = received
        .iter()
        .find(|request| request.method.as_str() == "PATCH")
        .expect("must stamp the override marker via PATCH");
    let patch_body: serde_json::Value =
        serde_json::from_slice(&patch.body).expect("patch body json");
    let title = patch_body
        .get("title")
        .and_then(serde_json::Value::as_str)
        .expect("patched title");
    assert!(
        title.starts_with("[override-approved] "),
        "title must carry the override marker, got: {title}"
    );
    let body = patch_body
        .get("body")
        .and_then(serde_json::Value::as_str)
        .expect("patched body");
    assert!(
        body.contains("## Approval override") && body.contains("Reason:"),
        "body must carry the override section with the reason, got: {body}"
    );
}

#[tokio::test]
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
#[expect(
    clippy::expect_used,
    reason = "a failed setup, request or decode step should fail this test at the named step; the asserted values stay as written"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
async fn override_by_unauthorized_user_declines_without_approving() {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let cheap = Arc::new(ScriptedCheapProvider {
        intent: "approval_request",
        has_explanation: true,
        explanation: "whatever",
    });
    let llm = Router::new()
        .with(ModelTier::Embedding, Arc::new(ConstantEmbedder))
        .with(ModelTier::Cheap, cheap);

    mount_open_pr(&server, "chore(release): v0.8.1", "chore(release): v0.8.1").await;
    mount_metadata_block(&server).await;
    // No `.auto_review.yaml` (default 404) -> empty allow-list -> nobody may override.
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 7})))
        .mount(&server)
        .await;

    let handler = ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    };
    handler
        .handle(
            ctx_with("mallory"),
            ChatCommand::ReviewCorrection("Just approve it.".into()),
        )
        .await
        .expect("ok");

    let received = server.received_requests().await.expect("requests");
    let approvals = received
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/pulls/42/reviews"
        })
        .count();
    assert_eq!(approvals, 0, "unauthorized user must not get an approval");
    let declines = received
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/issues/42/comments"
        })
        .count();
    assert_eq!(declines, 1, "must post a decline comment");
}

#[tokio::test]
#[expect(
    clippy::default_numeric_fallback,
    reason = "serde_json::json! numbers here are untyped JSON wire values in the mocked Forgejo payload; type suffixes would edit the fixture without changing the bytes sent"
)]
#[expect(
    clippy::expect_used,
    reason = "a failed setup, request or decode step should fail this test at the named step; the asserted values stay as written"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
async fn authorized_override_without_a_reason_asks_for_why_and_does_not_approve() {
    let server = MockServer::start().await;
    let forgejo = ForgejoClient::new(&server.uri(), "tok").expect("client");
    let learnings = InMemoryLearningsStore::new();
    let cheap = Arc::new(ScriptedCheapProvider {
        intent: "approval_request",
        has_explanation: false,
        explanation: "",
    });
    let llm = Router::new()
        .with(ModelTier::Embedding, Arc::new(ConstantEmbedder))
        .with(ModelTier::Cheap, cheap);

    mount_open_pr(&server, "feat: thing", "does the thing").await;
    mount_thread_inventory_identity(&server).await;
    mount_metadata_block(&server).await;
    mount_base_config(&server, "override_approvers:\n  - carol\n").await;
    Mock::given(method("POST"))
        .and(path("/api/v1/repos/alice/widgets/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 8})))
        .mount(&server)
        .await;

    let handler = ChatHandler {
        findings: None,
        host: &forgejo,
        llm: &llm,
        learnings: &learnings,
        dispatcher: None,
    };
    handler
        .handle(
            ctx_with("carol"),
            ChatCommand::ReviewCorrection("approve please".into()),
        )
        .await
        .expect("ok");

    let received = server.received_requests().await.expect("requests");
    let approvals = received
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/pulls/42/reviews"
        })
        .count();
    assert_eq!(approvals, 0, "must not approve without a stated reason");
    let reply_request = received
        .iter()
        .find(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/issues/42/comments"
        })
        .expect("the handler should ask for a reason");
    let reply: serde_json::Value = reply_request.body_json().expect("reply body JSON");
    assert!(reply
        .get("body")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|body| body.contains("Please reply explaining why")));
}
