//! Signed GitHub App webhook intake.

use crate::dedup::CheckResult;
use crate::github_review::{schedule, schedule_comment};
use crate::webhook::{accept_close, candidate_response, ReviewEdits};
use crate::{AppState, GitHubDeps};
use alloc::sync::Arc;
use ar_chat::{parse_chat_command, ChatCommand, ChatContext, ChatHandler};
use ar_github::{
    verify_webhook_signature, AppReviewHost, InstallationRef, IssueCommentEvent, PullRequestEvent,
    PullRequestReviewCommentEvent, WebhookRepository, WebhookSignatureError, WebhookUser,
};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use core::time::Duration;
use serde::Deserialize;
use tokio::time::timeout;

/// Header carrying the HMAC signature.
const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// Header identifying the webhook event type.
const EVENT_HEADER: &str = "x-github-event";
/// Header carrying the delivery identifier used for deduplication.
const DELIVERY_HEADER: &str = "x-github-delivery";
/// Cap the input to PR and review-comment decoders independently of Axum's body limit.
const MAX_PR_PAYLOAD_BYTES: usize = 1 << 20;
/// Leave time to acknowledge the delivery within GitHub's 10-second deadline.
const REPLY_PARENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Fields shared by issue comments and pull request review comments.
struct CommentEvent<'event> {
    /// Event action, such as `created`.
    action: &'event str,
    /// Comment text.
    body: &'event str,
    /// Id of the triggering comment, distinct from any reply parent.
    comment_id: u64,
    /// Whether this comment is on the automatic follow-up surface.
    follow_up: bool,
    /// GitHub App installation supplied with the event.
    installation: Option<InstallationRef>,
    /// Pull request number within the repository.
    pr_number: u64,
    /// Parent comment of an inline reply.
    reply_parent: Option<u64>,
    /// Repository containing the pull request.
    repository: &'event WebhookRepository,
    /// Account that sent the event.
    sender: &'event WebhookUser,
}

/// GitHub adds a parent ID only on replies, not on new inline threads.
#[derive(Deserialize)]
struct ReviewCommentReply {
    /// Comment containing the optional parent ID.
    comment: ReplyParent,
}

/// Parent link on an inline reply.
#[derive(Deserialize)]
struct ReplyParent {
    /// GitHub comment ID of the thread parent.
    in_reply_to_id: Option<u64>,
}

/// Chat admitted by a mention or awaiting verification of the thread parent.
enum IncomingChat {
    /// Command explicitly addressed to the bot.
    Explicit(ChatCommand),
    /// Unmentioned comment in an inline review thread.
    InlineReply {
        /// Candidate parent ID from the signed webhook.
        parent_id: u64,
        /// Human reply text.
        body: String,
    },
}

/// Outcomes that finish a delivery before any new work is scheduled.
enum ChatAdmission {
    /// This delivery has already been accepted.
    Duplicate,
    /// The parent could not be verified and the delivery may be retried.
    Unavailable,
}

impl ChatAdmission {
    /// Convert an early outcome to the appropriate webhook response.
    fn response(self) -> Response {
        match self {
            Self::Duplicate => (StatusCode::OK, "duplicate").into_response(),
            Self::Unavailable => reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "review comment ownership lookup unavailable",
            ),
        }
    }
}

impl CommentEvent<'_> {
    /// Pick a chat entry point from the command and eligible reply surface.
    fn incoming_chat(
        &self,
        parsed: Option<ChatCommand>,
        verify_inline_reply: bool,
    ) -> Option<IncomingChat> {
        match parsed {
            Some(ChatCommand::NotMentioned) if verify_inline_reply => self
                .reply_parent
                .filter(|_| !self.body.trim().is_empty())
                .map(|parent_id| IncomingChat::InlineReply {
                    parent_id,
                    body: self.body.trim().to_owned(),
                }),
            Some(ChatCommand::NotMentioned) | None => None,
            Some(command) => Some(IncomingChat::Explicit(command)),
        }
    }

    /// Only human comment creations may trigger chat commands or follow-ups.
    fn is_human_creation(&self, bot_login: &str) -> bool {
        self.action == "created"
            && !self.sender.is_bot()
            && !self.sender.login.eq_ignore_ascii_case(bot_login)
    }
}

/// Clone GitHub webhook dependencies only when authentication is configured.
fn configured_github(state: &AppState) -> Option<GitHubDeps> {
    state
        .github
        .clone()
        .filter(|github| !github.webhook_secret.is_empty())
}

/// `POST /webhooks/github`.
///
/// 1. Applies the shared webhook rate limit.
/// 2. Verifies `X-Hub-Signature-256` against the GitHub App webhook secret
///    before parsing anything.
/// 3. Drops redelivered `X-GitHub-Delivery` ids.
/// 4. Routes mentions and replies to bot-owned review comments to the chat
///    handler and schedules eligible pull requests once their checks allow it.
#[inline]
pub async fn handle(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(github) = configured_github(&state) else {
        return reject(StatusCode::NOT_FOUND, "github webhooks not configured");
    };

    if let Some(bucket) = state.webhook_rate_limit.as_ref() {
        if !bucket.try_take() {
            state.metrics.record_rate_limited();
            return reject(StatusCode::TOO_MANY_REQUESTS, "rate limit");
        }
    }

    let Some(signature) = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        state.metrics.record_signature_failure();
        return reject(StatusCode::UNAUTHORIZED, "missing signature");
    };
    if let Err(error) = verify_webhook_signature(&github.webhook_secret, &body, signature) {
        state.metrics.record_signature_failure();
        let status = match error {
            WebhookSignatureError::Mismatch => StatusCode::UNAUTHORIZED,
            WebhookSignatureError::InvalidFormat | WebhookSignatureError::InvalidHex => {
                StatusCode::BAD_REQUEST
            }
            WebhookSignatureError::InvalidSecret => StatusCode::INTERNAL_SERVER_ERROR,
        };
        return reject(status, &format!("signature: {error}"));
    }

    let event = headers
        .get(EVENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    state.metrics.record_event(event);

    if !matches!(
        event,
        "pull_request" | "issue_comment" | "pull_request_review_comment"
    ) && is_duplicate(&state, &headers).await
    {
        return (StatusCode::OK, "duplicate").into_response();
    }

    match event {
        "ping" => (StatusCode::OK, "pong").into_response(),
        "pull_request" => handle_pull_request(&state, github, &body, &headers).await,
        "issue_comment" => {
            let evt: IssueCommentEvent = match serde_json::from_slice(&body) {
                Ok(evt) => evt,
                Err(error) => return payload_failure(&state, &error),
            };
            if !evt.is_pull_request_comment() {
                return if is_duplicate(&state, &headers).await {
                    (StatusCode::OK, "duplicate").into_response()
                } else {
                    accepted()
                };
            }
            handle_comment(
                &state,
                &github,
                CommentEvent {
                    action: &evt.action,
                    body: evt.comment.body(),
                    comment_id: evt.comment.id,
                    sender: &evt.sender,
                    repository: &evt.repository,
                    installation: evt.installation,
                    pr_number: evt.issue.number,
                    follow_up: true,
                    reply_parent: None,
                },
                &headers,
            )
            .await
        }
        "pull_request_review_comment" => {
            handle_review_comment(&state, &github, &body, &headers).await
        }
        other => {
            tracing::debug!(event = other, "ignoring github webhook event");
            accepted()
        }
    }
}

/// Route an inline review comment and its optional parent.
async fn handle_review_comment(
    state: &AppState,
    github: &GitHubDeps,
    body: &[u8],
    headers: &HeaderMap,
) -> Response {
    if !pr_payload_fits_limit(body) {
        return reject(
            StatusCode::PAYLOAD_TOO_LARGE,
            "review comment payload too large",
        );
    }
    let evt: PullRequestReviewCommentEvent = match serde_json::from_slice(body) {
        Ok(evt) => evt,
        Err(error) => return payload_failure(state, &error),
    };
    let reply_parent = serde_json::from_slice::<ReviewCommentReply>(body)
        .ok()
        .and_then(|reply| reply.comment.in_reply_to_id);
    handle_comment(
        state,
        github,
        CommentEvent {
            action: &evt.action,
            body: evt.comment.body(),
            comment_id: evt.comment.id,
            sender: &evt.sender,
            repository: &evt.repository,
            installation: evt.installation,
            pr_number: evt.pull_request.number,
            follow_up: reply_parent.is_some(),
            reply_parent,
        },
        headers,
    )
    .await
}

/// Extract the delivery identifier shared by original deliveries and redeliveries.
fn delivery_id(headers: &HeaderMap) -> Option<&str> {
    headers.get(DELIVERY_HEADER)?.to_str().ok()
}

/// Recognize redeliveries without colliding with Forgejo delivery IDs.
async fn is_duplicate(state: &AppState, headers: &HeaderMap) -> bool {
    let (Some(dedup), Some(delivery_id)) = (state.webhook_dedup.as_ref(), delivery_id(headers))
    else {
        return false;
    };
    match dedup
        .check_and_record(&format!("github:{delivery_id}"))
        .await
    {
        Ok(CheckResult::Duplicate) => {
            state.metrics.record_duplicate();
            true
        }
        Ok(CheckResult::FirstSight) => false,
        Err(error) => {
            // Fail open, matching the Forgejo route.
            tracing::warn!(%error, delivery_id, "github dedup check failed; handling anyway");
            false
        }
    }
}

/// Skip the parent lookup on deliveries already accepted by this gateway.
async fn was_recorded(state: &AppState, headers: &HeaderMap) -> bool {
    let (Some(dedup), Some(delivery_id)) = (state.webhook_dedup.as_ref(), delivery_id(headers))
    else {
        return false;
    };
    match dedup.contains(&format!("github:{delivery_id}")).await {
        Ok(recorded) => recorded,
        Err(error) => {
            tracing::warn!(%error, delivery_id, "github dedup read failed; checking ownership anyway");
            false
        }
    }
}

/// Bound resource use before decoding fixed-shape PR and review-comment DTOs.
/// The repository's `CodeQL` extension `github-pr-payload` models this guard.
fn pr_payload_fits_limit(body: &[u8]) -> bool {
    body.len() <= MAX_PR_PAYLOAD_BYTES
}

/// Parse the signed PR delivery and schedule its readiness watch.
async fn handle_pull_request(
    state: &AppState,
    github: GitHubDeps,
    body: &[u8],
    headers: &HeaderMap,
) -> Response {
    let duplicate = || is_duplicate(state, headers);
    if !pr_payload_fits_limit(body) {
        return if duplicate().await {
            (StatusCode::OK, "duplicate").into_response()
        } else {
            reject(
                StatusCode::PAYLOAD_TOO_LARGE,
                "pull request payload too large",
            )
        };
    }
    // The signed delivery is bounded above. The DTO has a fixed shape and
    // ignores additional GitHub fields without allocating a JSON value tree.
    let parsed = serde_json::from_slice::<PullRequestEvent<ReviewEdits>>(body);
    let retry_on_full = parsed.as_ref().is_ok_and(|event| event.action == "edited");
    if !retry_on_full && duplicate().await {
        return (StatusCode::OK, "duplicate").into_response();
    }
    let evt = match parsed {
        Ok(evt) => evt,
        Err(error) => return payload_failure(state, &error),
    };
    if evt.action == "closed" {
        return accept_close(
            state,
            "github",
            evt.repository.owner.login,
            evt.repository.name,
            evt.number,
            evt.pull_request.head.sha,
            evt.pull_request.merged,
        );
    }
    let result = schedule(state, github, evt, async {
        retry_on_full && duplicate().await
    })
    .await;
    candidate_response(result, retry_on_full)
}

/// Whether a chat command can resolve to a re-review.
fn may_request_re_review(command: &ChatCommand) -> bool {
    matches!(
        *command,
        ChatCommand::ReReview | ChatCommand::Freeform(_) | ChatCommand::ReviewCorrection(_)
    )
}

/// Admit implicit chat only when GitHub confirms the parent belongs to this app.
async fn verify_reply_parent(
    host: &AppReviewHost,
    evt: &CommentEvent<'_>,
    bot_login: &str,
    parent_id: u64,
) -> Option<bool> {
    let owner = &evt.repository.owner.login;
    let repo = &evt.repository.name;
    let lookup = async {
        if let Some(installation) = evt.installation {
            host.remember_installation(owner, repo, installation.id)
                .await;
        }
        let token = host.installation_token_for(owner, repo).await?;
        host.client()
            .is_owned_review_comment(owner, repo, evt.pr_number, parent_id, bot_login, &token)
            .await
    };
    match timeout(REPLY_PARENT_TIMEOUT, lookup).await {
        Ok(Ok(is_owned)) => Some(is_owned),
        Ok(Err(error)) => {
            tracing::warn!(parent_id, %error, "GitHub review comment ownership lookup failed");
            None
        }
        Err(_) => {
            tracing::warn!(
                parent_id,
                "GitHub review comment ownership lookup timed out"
            );
            None
        }
    }
}

/// Resolve implicit ownership before consuming a delivery that may need a retry.
async fn resolve_chat(
    state: &AppState,
    github: &GitHubDeps,
    evt: &CommentEvent<'_>,
    incoming: Option<IncomingChat>,
    headers: &HeaderMap,
) -> Result<Option<ChatCommand>, ChatAdmission> {
    match incoming {
        Some(IncomingChat::Explicit(command)) => Ok(Some(command)),
        Some(IncomingChat::InlineReply { parent_id, body }) => {
            if was_recorded(state, headers).await {
                state.metrics.record_duplicate();
                return Err(ChatAdmission::Duplicate);
            }
            let Some(owned) =
                verify_reply_parent(github.host.as_ref(), evt, &github.bot_login, parent_id).await
            else {
                return Err(ChatAdmission::Unavailable);
            };
            Ok(owned.then_some(ChatCommand::Freeform(body)))
        }
        None => Ok(None),
    }
}

/// Schedules automatic follow-ups unless chat owns the re-review.
async fn handle_comment(
    state: &AppState,
    github: &GitHubDeps,
    evt: CommentEvent<'_>,
    headers: &HeaderMap,
) -> Response {
    let human_creation = evt.is_human_creation(&github.bot_login);
    let parsed = human_creation.then(|| parse_chat_command(evt.body, &github.bot_name));
    let may_re_review = github.chat.is_some() && parsed.as_ref().is_some_and(may_request_re_review);
    let reservation = match (
        human_creation,
        evt.follow_up || may_re_review,
        evt.installation,
    ) {
        (true, true, Some(installation)) => {
            // A failed reservation must leave the delivery ID available to a retry.
            let Some(permit) = github.review_candidates.reserve_comment() else {
                return reject(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "follow-up head lookup queue is full",
                );
            };
            Some((installation, permit))
        }
        _ => None,
    };
    let incoming = evt.incoming_chat(parsed, github.chat.is_some() && reservation.is_some());
    let resolved_chat = match resolve_chat(state, github, &evt, incoming, headers).await {
        Ok(resolved) => resolved,
        Err(admission) => return admission.response(),
    };
    if is_duplicate(state, headers).await {
        return (StatusCode::OK, "duplicate").into_response();
    }
    let follow_up = reservation.map(|(installation, permit)| {
        let app = state.clone();
        let deps = github.clone();
        let repository = evt.repository.clone();
        let number = evt.pr_number;
        move || schedule_comment(&app, deps, &repository, number, installation, permit)
    });
    let Some(command) = resolved_chat else {
        if let Some(schedule) = follow_up {
            schedule();
        }
        return accepted();
    };
    let owner = evt.repository.owner.login.clone();
    let repo = evt.repository.name.clone();
    let host = Arc::clone(&github.host);
    if let Some(installation) = evt.installation {
        host.remember_installation(&owner, &repo, installation.id)
            .await;
    }

    let Some(chat) = github.chat.clone() else {
        if let Some(schedule) = follow_up {
            schedule();
        }
        log_unconfigured_chat(state, &evt);
        return accepted();
    };

    let ordinary_follow_up = evt.follow_up;
    let issue_number = evt.pr_number;
    let comment_id = evt.comment_id;
    let findings = state.findings.clone();
    let commenter_login = evt.sender.login.clone();
    let dispatcher = Arc::clone(&github.dispatcher);
    let bot_login = Arc::clone(&github.bot_login);
    let metrics = Arc::clone(&state.metrics);
    tokio::spawn(async move {
        let handler = ChatHandler {
            findings: findings.as_deref(),
            host: host.as_ref(),
            llm: &chat.llm,
            learnings: chat.learnings.as_ref(),
            dispatcher: Some(dispatcher),
        };
        let ctx = ChatContext {
            source_comment_id: Some(comment_id),
            pr_author_login: None,
            owner: &owner,
            repo: &repo,
            issue_number,
            commenter_login: &commenter_login,
            bot_login: &bot_login,
            reply_to_comment_id: None,
        };
        metrics.record_chat_command();
        let route = handler.resolve_route(&ctx, &command).await;
        if let Some(schedule) = follow_up.filter(|_| {
            route.needs_automatic_admission() || (ordinary_follow_up && !route.is_re_review())
        }) {
            schedule();
        }
        if let Err(error) = handler
            .handle_resolved_observed(ctx, command, &route, |verb| metrics.record_feedback(verb))
            .await
        {
            tracing::error!(
                %owner, %repo, pr = issue_number, %error,
                "github chat handler failed"
            );
        }
    });
    accepted()
}

/// Report a recognized command when chat is disabled.
fn log_unconfigured_chat(state: &AppState, evt: &CommentEvent<'_>) {
    state.metrics.record_chat_command();
    state.metrics.record_chat_unconfigured();
    tracing::warn!(
        repo = %evt.repository.full_name,
        pr = evt.pr_number,
        "github chat command received but chat is not configured; ignoring"
    );
}

/// Records a payload decode failure and returns its HTTP response.
fn payload_failure(state: &AppState, error: &serde_json::Error) -> Response {
    state.metrics.record_payload_failure();
    reject(StatusCode::BAD_REQUEST, &format!("payload decode: {error}"))
}

/// Acknowledges an event with an empty response body.
fn accepted() -> Response {
    (StatusCode::ACCEPTED, "").into_response()
}

/// Logs a rejected request and returns its status and message.
fn reject(status: StatusCode, msg: &str) -> Response {
    tracing::warn!(%status, msg, "rejecting github webhook");
    (status, msg.to_owned()).into_response()
}

#[cfg(test)]
mod tests {
    use super::DELIVERY_HEADER;
    use crate::dedup::RecentDeliveries;
    use crate::{build_router, AppState, GitHubDeps};
    use alloc::sync::Arc;
    use ar_forge::{CommitStatus, CommitStatusState, ReviewHost as _};
    use ar_llm::testing::ScriptedProvider;
    use ar_orchestrator::dispatcher::ReviewPreparation;
    use ar_orchestrator::review_history::PrKey;
    use ar_orchestrator::{JobDispatcher, NoOpDispatcher, ReviewJob};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use core::time::Duration;
    use std::sync::Mutex;
    use tokio::sync::{mpsc, Notify};
    use tokio::time::{advance, pause, resume, sleep, timeout};
    use tower::ServiceExt as _;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate};

    const APP_ID: u64 = 12_345;
    const COMMENT_ID: u64 = 1;
    const INSTALLATION_ID: u64 = 42;
    const PR_NUMBER: u64 = 42;
    const REVIEW_PARENT_ID: u64 = 123;
    struct RecordingDispatcher {
        seen: Mutex<Vec<ReviewJob>>,
    }

    impl RecordingDispatcher {
        #[expect(
            clippy::unwrap_used,
            reason = "The test dispatcher mutex must be available to record or inspect jobs"
        )]
        fn jobs(&self) -> Vec<ReviewJob> {
            self.seen.lock().unwrap().clone()
        }

        fn new() -> Arc<Self> {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl JobDispatcher for RecordingDispatcher {
        #[expect(
            clippy::unwrap_used,
            reason = "The test dispatcher mutex must be available to record or inspect jobs"
        )]
        async fn dispatch(&self, job: ReviewJob) {
            self.seen.lock().unwrap().push(job);
        }
    }

    #[derive(Default)]
    struct QueuedDispatcher {
        queued: Notify,
        seen: Mutex<Vec<ReviewJob>>,
        slot: Notify,
    }

    #[async_trait]
    impl JobDispatcher for QueuedDispatcher {
        #[expect(
            clippy::unwrap_used,
            reason = "The test dispatcher mutex must be available to record or inspect jobs"
        )]
        async fn dispatch(&self, job: ReviewJob) {
            self.seen.lock().unwrap().push(job);
        }

        async fn dispatch_when_ready(&self, _key: PrKey, prepare: ReviewPreparation) {
            self.queued.notify_one();
            self.slot.notified().await;
            if let Some(review) = prepare.await {
                self.dispatch(review.job).await;
            }
        }
    }

    #[expect(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::string_slice,
        reason = "Extract the fixed ASCII PEM fixture using its known markers"
    )]
    fn test_private_key() -> &'static str {
        let source = include_str!("../../ar-github/tests/app_jwt.rs");
        let start = source
            .find("-----BEGIN PRIVATE KEY-----")
            .expect("key start");
        let end = source.find("-----END PRIVATE KEY-----").expect("key end")
            + "-----END PRIVATE KEY-----".len();
        &source[start..end]
    }

    #[expect(
        clippy::expect_used,
        reason = "The fixed test key and mock URL must construct a valid client"
    )]
    fn app_host(base: &str) -> Arc<ar_github::AppReviewHost> {
        let signer = ar_github::GitHubAppJwt::from_rsa_pem(12345, test_private_key().as_bytes())
            .expect("signer");
        let client = ar_github::Client::with_app_signer(base, signer).expect("client");
        Arc::new(ar_github::AppReviewHost::new(client))
    }

    fn github_deps(base: &str, dispatcher: Arc<dyn JobDispatcher>) -> GitHubDeps {
        GitHubDeps::new("github-secret", app_host(base), dispatcher)
            .with_bot_identity("auto-review[bot]", "auto-review")
    }

    async fn mount_installation_token(github: &MockServer, installation_id: u64) {
        Mock::given(method("POST"))
            .and(path(format!(
                "/app/installations/{installation_id}/access_tokens"
            )))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_installation",
                "expires_at": "2099-01-01T00:00:00Z"
            })))
            .mount(github)
            .await;
    }

    async fn mount_pull_request(github: &MockServer, head_sha: &str) {
        mount_pr(github, head_sha, false).await;
    }

    async fn mount_pr(github: &MockServer, head_sha: &str, draft: bool) {
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .and(header("authorization", "Bearer ghs_installation"))
            .respond_with(pr_response(head_sha, draft))
            .mount(github)
            .await;
    }

    fn pr_response(head_sha: &str, draft: bool) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": PR_NUMBER,
            "title": "feat: github review",
            "body": null,
            "draft": draft,
            "state": "open",
            "head": {"ref": "topic", "sha": head_sha},
            "base": {"ref": "main", "sha": "cafef00d"}
        }))
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn ci_review_endpoint_acknowledges_legacy_github_request_without_dispatch() {
        let github = MockServer::start().await;
        mount_installation_token(&github, 42).await;
        mount_pull_request(&github, "deadbeef").await;

        let forgejo_dispatcher = RecordingDispatcher::new();
        let github_dispatcher = RecordingDispatcher::new();
        let app = build_router(
            AppState::new(
                "forgejo-secret",
                Arc::<RecordingDispatcher>::clone(&forgejo_dispatcher),
            )
            .with_ci_review_token("action-token")
            .with_github(github_deps(
                &github.uri(),
                Arc::<RecordingDispatcher>::clone(&github_dispatcher),
            )),
        );

        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "provider": "github",
                    "installation_id": INSTALLATION_ID,
                    "owner": "o",
                    "repo": "r",
                    "pr_number": PR_NUMBER,
                    "head_sha": "deadbeef"
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(forgejo_dispatcher.jobs().is_empty());
        assert!(github_dispatcher.jobs().is_empty());
        assert!(github.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_rejects_oversized_signed_payload() {
        let github = MockServer::start().await;
        let deps = github_deps(&github.uri(), Arc::new(NoOpDispatcher));
        let mut payload = serde_json::to_vec(&serde_json::json!({
            "action": "opened",
            "number": PR_NUMBER,
            "pull_request": {"draft": false, "head": {"sha": "deadbeef"}},
            "repository": {"name": "r", "full_name": "o/r", "owner": {"login": "o", "type": "User"}},
            "installation": {"id": INSTALLATION_ID}
        })).unwrap();
        // Still valid JSON, and below Axum's default 2 MiB limit.
        payload.resize((1 << 20) + 1, b' ');
        let signature = sign(&deps.webhook_secret, &payload);
        let app = build_router(AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps));
        let resp = app
            .oneshot(github_request("pull_request", &payload, Some(&signature)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(github.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_review_comment_webhook_rejects_oversized_signed_payload() {
        let github = MockServer::start().await;
        let deps = github_deps(&github.uri(), Arc::new(NoOpDispatcher));
        let comment_id: u64 = 124;
        let parent_id: u64 = 123;
        let mut payload = serde_json::to_vec(&serde_json::json!({
            "action": "created",
            "comment": {
                "id": comment_id,
                "in_reply_to_id": parent_id,
                "body": "Can you explain this?",
                "user": {"login": "alice", "type": "User"}
            },
            "pull_request": {"number": PR_NUMBER},
            "repository": {"name": "r", "full_name": "o/r", "owner": {"login": "o", "type": "User"}},
            "sender": {"login": "alice", "type": "User"},
            "installation": {"id": INSTALLATION_ID}
        })).unwrap();
        payload.resize((1 << 20) + 1, b' ');
        let signature = sign(&deps.webhook_secret, &payload);
        let app = build_router(AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps));
        let resp = app
            .oneshot(github_request(
                "pull_request_review_comment",
                &payload,
                Some(&signature),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(github.received_requests().await.unwrap().is_empty());
    }

    async fn mount_policy(github: &MockServer, config: &str) {
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/.auto_review.yaml"))
            .and(query_param("ref", "main"))
            .respond_with(ResponseTemplate::new(200).set_body_string(config))
            .mount(github)
            .await;
    }

    async fn mount_required_ci(github: &MockServer) {
        mount_policy(
            github,
            "github_automatic_review:\n  required_checks:\n    Test: pass\n",
        )
        .await;
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn mount_review_status(github: &MockServer, state: &Arc<AtomicUsize>) {
        let last_write = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&last_write);
        let writes = Arc::clone(state);
        Mock::given(method("POST"))
            .and(path("/repos/o/r/statuses/deadbeef"))
            .and(header("authorization", "Bearer ghs_installation"))
            .respond_with(move |request: &MockRequest| {
                let mut status: serde_json::Value = request.body_json().unwrap();
                let fields = status.as_object_mut().unwrap();
                let id = writes.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                fields.insert("id".into(), serde_json::json!(id));
                fields.insert(
                    "creator".into(),
                    serde_json::json!({"login": "auto-review[bot]"}),
                );
                *captured.lock().unwrap() = Some(status);
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": id}))
            })
            .mount(github)
            .await;
        let reviewed_id: u64 = 2;
        let latest = Arc::clone(state);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/commits/deadbeef/statuses"))
            .respond_with(move |_: &MockRequest| {
                let statuses = if let Some(status) = last_write.lock().unwrap().as_ref() {
                    serde_json::json!([status])
                } else if latest.load(Ordering::SeqCst) == 0 {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{"id": reviewed_id, "state": "success", "context": "Auto_Review", "creator": {"login": "auto-review[bot]"}}])
                };
                ResponseTemplate::new(200).set_body_json(statuses)
            })
            .mount(github)
            .await;
    }

    #[tokio::test]
    async fn github_pr_webhook_reports_wait_timeout_without_dispatch() {
        github_wait_timeout_case(false, false).await;
    }

    #[tokio::test]
    async fn github_pr_webhook_timeout_preserves_a_newer_review_status() {
        github_wait_timeout_case(true, false).await;
    }

    #[tokio::test]
    async fn github_pr_webhook_unreadable_check_prevents_dispatch() {
        github_wait_timeout_case(false, true).await;
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_restarts_wait_after_reopening_the_same_commit() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_required_ci(&github).await;
        let closed = Arc::new(AtomicUsize::new(0));
        let pr_state = Arc::clone(&closed);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(move |_: &MockRequest| {
                let state = if pr_state.load(Ordering::SeqCst) == 0 { "open" } else { "closed" };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": PR_NUMBER, "title": "feat: github review", "draft": false, "state": state,
                    "head": {"ref": "topic", "sha": "deadbeef"}, "base": {"ref": "main", "sha": "cafef00d"}
                }))
            })
            .mount(&github).await;
        let status = Arc::new(AtomicUsize::new(0));
        mount_review_status(&github, &status).await;
        let deps = github_deps(&github.uri(), RecordingDispatcher::new());
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        let response = app
            .clone()
            .oneshot(opened_pr_request(&deps.webhook_secret))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_until_at_least(&status, 1).await;

        closed.store(1, Ordering::SeqCst);
        pause();
        advance(Duration::from_secs(30)).await;
        resume();
        wait_for_watch_exit(&deps).await;
        assert_eq!(
            status.load(Ordering::SeqCst),
            2,
            "closing should retire the pending status"
        );
        closed.store(0, Ordering::SeqCst);

        let reopened = app
            .oneshot(pr_request(&deps.webhook_secret, "reopened"))
            .await
            .unwrap();
        assert_eq!(reopened.status(), StatusCode::ACCEPTED);
        wait_until_at_least(&status, 3).await;
        let requests = github.received_requests().await.unwrap();
        let history: Vec<String> = requests
            .iter()
            .filter(|request| request.url.path() == "/repos/o/r/statuses/deadbeef")
            .map(|request| {
                let body: serde_json::Value = request.body_json().unwrap();
                body.get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(history, ["pending", "error", "pending"]);
    }

    #[tokio::test]
    async fn github_pr_webhook_unknown_conclusion_does_not_complete_gate() {
        github_check_gate_case("Test", "unknown_conclusion").await;
    }

    #[tokio::test]
    async fn github_pr_webhook_wrong_case_does_not_complete_gate() {
        github_check_gate_case("test", "success").await;
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_check_gate_case(name: &'static str, conclusion: &'static str) {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_policy(
            &github,
            "automatic_review:\n  required_checks:\n    Test: complete\n",
        )
        .await;
        mount_pull_request(&github, "deadbeef").await;
        mount_review_status(&github, &Arc::new(AtomicUsize::new(0))).await;
        let reads = Arc::new(AtomicUsize::new(0));
        let check_reads = Arc::clone(&reads);
        let one_check: usize = 1;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/commits/deadbeef/check-runs"))
            .respond_with(move |_: &MockRequest| {
                check_reads.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total_count": one_check, "check_runs": [
                        {"name": name, "status": "completed", "conclusion": conclusion}
                    ]
                }))
            })
            .mount(&github)
            .await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        let response = app
            .oneshot(opened_pr_request(&deps.webhook_secret))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        // A successful admission uses two reads. Require another read without
        // ever changing the fixture, or observe a premature dispatch.
        timeout(Duration::from_secs(2), async {
            while dispatcher.jobs().is_empty() && reads.load(Ordering::SeqCst) < 3 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            dispatcher.jobs().is_empty(),
            "{name}/{conclusion} must not satisfy the complete gate"
        );
        assert!(reads.load(Ordering::SeqCst) >= 3);
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_wait_timeout_case(with_manual_review: bool, unreadable: bool) {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_required_ci(&github).await;
        mount_pull_request(&github, "deadbeef").await;
        let status = Arc::new(AtomicUsize::new(0));
        mount_review_status(&github, &status).await;
        let check_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&check_reads);
        let one_check: usize = 1;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/commits/deadbeef/check-runs"))
            .respond_with(move |_: &MockRequest| {
                reads.fetch_add(1, Ordering::SeqCst);
                if unreadable {
                    return ResponseTemplate::new(502);
                }
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total_count": one_check, "check_runs": [{"name": "Test", "status": "in_progress"}]
                }))
            })
            .mount(&github)
            .await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let delivery = opened_pr_request(&deps.webhook_secret);
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        let response = app.oneshot(delivery).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        wait_until_at_least(&check_reads, 1).await;
        assert_eq!(status.load(Ordering::SeqCst), 1);
        if with_manual_review {
            let result = CommitStatus {
                context: "auto_review".into(),
                description: "manual review finished".into(),
                state: CommitStatusState::Success,
                target_url: String::new(),
            };
            deps.host
                .post_commit_status("o", "r", "deadbeef", &result)
                .await
                .unwrap();
        }
        pause();
        advance(Duration::from_hours(2)).await;
        resume();
        wait_for_watch_exit(&deps).await;

        assert!(dispatcher.jobs().is_empty());
        let requests = github.received_requests().await.unwrap();
        let writes: Vec<serde_json::Value> = requests
            .iter()
            .filter(|request| request.url.path() == "/repos/o/r/statuses/deadbeef")
            .map(|request| request.body_json().unwrap())
            .collect();
        assert_eq!(writes.len(), 2);
        let latest = writes.last().unwrap();
        assert_eq!(latest.get("context").unwrap(), "auto_review");
        if with_manual_review {
            assert_eq!(latest.get("state").unwrap(), "success");
        } else {
            assert_eq!(latest.get("state").unwrap(), "error");
            assert!(latest
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap()
                .contains("re-review"));
        }
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn wait_for_watch_exit(deps: &GitHubDeps) {
        timeout(Duration::from_secs(2), async {
            while !deps.review_candidates.is_empty().await {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_until_at_least(counter: &AtomicUsize, expected: usize) {
        assert!(
            timeout(Duration::from_secs(2), async {
                while counter.load(Ordering::SeqCst) < expected {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok(),
            "mock GitHub did not receive the expected requests"
        );
    }

    fn opened_pr_request(secret: &str) -> Request<Body> {
        pr_request(secret, "opened")
    }

    fn pr_request(secret: &str, action: &str) -> Request<Body> {
        pr_request_with_draft(secret, action, false)
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    fn pr_request_with_draft(secret: &str, action: &str, draft: bool) -> Request<Body> {
        let payload = serde_json::to_vec(&serde_json::json!({
            "action": action,
            "number": PR_NUMBER,
            "pull_request": {"draft": draft, "head": {"sha": "deadbeef"}},
            "repository": {"name": "r", "full_name": "o/r", "owner": {"login": "o", "type": "User"}},
            "installation": {"id": INSTALLATION_ID}
        }))
        .unwrap();
        let signature = sign(secret, &payload);
        github_request("pull_request", &payload, Some(&signature))
    }

    #[expect(clippy::indexing_slicing, reason = "Fixture fields are known")]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    fn followup_request(secret: &str, kind: &str, delivery: &str) -> Request<Body> {
        let parent: u64 = match kind {
            "reply-to-human" => 124,
            "reply-on-other-pr" => 125,
            "reply-in-other-repository" => 126,
            "reply-to-deleted-comment" => 127,
            _ => 123,
        };
        let mut payload: serde_json::Value =
            serde_json::from_slice(&issue_comment_payload("Please check this", "alice", "User"))
                .unwrap();
        match kind {
            "mention" | "mention-reply" => {
                payload["comment"]["body"] = "@auto-review help".into();
            }
            "re-review" | "re-review-reply" | "re-review-root" => {
                payload["comment"]["body"] = "@auto-review re-review".into();
            }
            "classified" | "classified-reply" => {
                payload["comment"]["body"] = "@auto-review take another look".into();
            }
            "question" => {
                payload["comment"]["body"] = "@auto-review what changed?".into();
            }
            _ => {}
        }
        let event = match kind {
            "title" | "body" | "base" | "bot-edit" => {
                payload["action"] = "edited".into();
                payload["number"] = PR_NUMBER.into();
                payload["pull_request"] = serde_json::json!({"head": {"sha": "deadbeef"}});
                let field = if kind == "bot-edit" { "body" } else { kind };
                payload["changes"] = serde_json::json!({field: {"from": null}});
                if kind == "bot-edit" {
                    payload["sender"]["type"] = "Bot".into();
                }
                "pull_request"
            }
            "reply"
            | "reply-to-human"
            | "reply-on-other-pr"
            | "reply-in-other-repository"
            | "reply-to-deleted-comment"
            | "bot-reply"
            | "mention-reply"
            | "re-review-reply"
            | "classified-reply"
            | "root"
            | "re-review-root" => {
                payload["pull_request"] = serde_json::json!({"number": PR_NUMBER});
                if !kind.ends_with("root") {
                    payload["comment"]["in_reply_to_id"] = parent.into();
                }
                if kind == "bot-reply" {
                    payload["sender"]["type"] = "Bot".into();
                }
                "pull_request_review_comment"
            }
            _ => {
                match kind {
                    "bot-comment" => payload["sender"]["type"] = "Bot".into(),
                    "edited-comment" => payload["action"] = "edited".into(),
                    "issue" => payload["issue"]["pull_request"] = serde_json::Value::Null,
                    _ => {}
                }
                "issue_comment"
            }
        };
        let body = serde_json::to_vec(&payload).unwrap();
        let mut request = github_request(event, &body, Some(&sign(secret, &body)));
        request
            .headers_mut()
            .insert(DELIVERY_HEADER, delivery.parse().unwrap());
        request
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Signed fixture and recorded evaluation must be available"
    )]
    async fn signed_close_evaluates_only_the_final_head_on_each_host() {
        let server = MockServer::start().await;
        for provider in ["forgejo", "github"] {
            let mut bytes = [0; 32];
            getrandom::fill(&mut bytes).unwrap();
            let secret = hex::encode(bytes);
            for (action, merged, setting) in [
                ("closed", true, None),
                ("closed", true, Some(0)),
                ("closed", false, Some(1)),
                ("opened", false, None),
                ("synchronize", false, None),
                ("synchronized", false, None),
            ] {
                let dispatcher = RecordingDispatcher::new();
                let mut state = AppState::new(
                    secret.as_str(),
                    Arc::<RecordingDispatcher>::clone(&dispatcher),
                )
                .with_github(GitHubDeps::new(
                    secret.as_str(),
                    app_host(&server.uri()),
                    Arc::<RecordingDispatcher>::clone(&dispatcher),
                ));
                let (tx, mut rx) = mpsc::channel(2);
                assert!(
                    rx.capacity() > 1,
                    "duplicate submissions must remain observable"
                );
                state.configure_outcomes(setting, tx);
                let payload = serde_json::to_vec(&serde_json::json!({
                    "action": action, "number": PR_NUMBER, "installation": {"id": INSTALLATION_ID},
                    "pull_request": {"number": PR_NUMBER, "title":"test", "draft": false,
                        "merged": merged, "merge_commit_sha":"cafebabe", "user":{"login":"u","id":PR_NUMBER},
                        "head":{"ref":"topic","sha":"deadbeef"}, "base":{"ref":"main","sha":"abcdef12"}},
                    "repository":{"name":"r","full_name":"o/r","default_branch":"main","owner":{"login":"o","id":PR_NUMBER}},
                    "sender":{"login":"u","id":INSTALLATION_ID}
                })).unwrap();
                let signature = sign(&secret, &payload);
                let request = if provider == "github" {
                    github_request("pull_request", &payload, Some(&signature))
                } else {
                    Request::post("/webhooks/forgejo")
                        .header("x-forgejo-event", "pull_request")
                        .header(
                            "x-forgejo-signature",
                            signature.trim_start_matches("sha256="),
                        )
                        .body(Body::from(payload))
                        .unwrap()
                };
                let response = build_router(state).oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                if action == "closed" {
                    assert!(dispatcher.jobs().is_empty());
                }
                if setting != Some(0) && action == "closed" {
                    let (key, head, status) = rx.try_recv().unwrap();
                    assert_eq!(key.provider, provider);
                    assert_eq!(
                        (key.owner.as_str(), key.repo.as_str(), key.pr_number),
                        ("o", "r", PR_NUMBER)
                    );
                    assert_eq!(head, "deadbeef");
                    assert_eq!(status, if merged { "merged" } else { "closed" });
                }
                rx.try_recv().unwrap_err();
            }
        }
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn signed_github_followups_force_live_same_head_reviews() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        )
        .with_bot_identity("auto-review[bot]", "auto-review");
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(16)))
                .with_github(deps.clone()),
        );
        for (index, kind) in [
            "title",
            "body",
            "comment",
            "reply",
            "mention",
            "mention-reply",
        ]
        .into_iter()
        .enumerate()
        {
            for status in [StatusCode::ACCEPTED, StatusCode::OK] {
                let request = followup_request(&deps.webhook_secret, kind, kind);
                assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
                assert!(
                    timeout(Duration::from_secs(2), async {
                        while dispatcher.jobs().len() <= index {
                            sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .is_ok(),
                    "{kind} should dispatch a follow-up"
                );
                wait_for_watch_exit(&deps).await;
                let jobs = dispatcher.jobs();
                assert_eq!(jobs.len(), index + 1);
                let job = jobs.last().unwrap();
                assert!(job.force, "{kind} must bypass same-head suppression");
                assert_eq!(job.head_sha, "deadbeef");
                assert_eq!(job.base_sha.as_deref(), Some("cafef00d"));
            }
        }
        for kind in [
            "base",
            "bot-edit",
            "bot-comment",
            "edited-comment",
            "issue",
            "root",
        ] {
            let request = followup_request(&deps.webhook_secret, kind, kind);
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::ACCEPTED
            );
        }
        wait_for_watch_exit(&deps).await;
        assert_eq!(dispatcher.jobs().len(), 6);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_edit_can_be_redelivered_after_candidate_saturation() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
                .with_github(deps.clone()),
        );
        let post = || {
            app.clone()
                .oneshot(followup_request(&deps.webhook_secret, "body", "retry-full"))
        };
        deps.review_candidates.set_candidate_queue_full(true).await;
        assert_eq!(
            post().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        deps.review_candidates.set_candidate_queue_full(false).await;
        assert_eq!(post().await.unwrap().status(), StatusCode::ACCEPTED);
        wait_for_watch_exit(&deps).await;
        assert_eq!(post().await.unwrap().status(), StatusCode::OK);
        wait_for_watch_exit(&deps).await;
        let jobs = dispatcher.jobs();
        assert_eq!(jobs.len(), 1);
        assert!(jobs.first().unwrap().force);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_comment_can_be_redelivered_after_lookup_saturation() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
                .with_github(deps.clone()),
        );
        let full = deps.review_candidates.fill_lookup_pool().unwrap();
        let request = followup_request(&deps.webhook_secret, "mention-reply", "retry-full");
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(full);
        let retry = followup_request(&deps.webhook_secret, "mention-reply", "retry-full");
        assert_eq!(
            app.oneshot(retry).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        wait_for_watch_exit(&deps).await;
        assert_eq!(dispatcher.jobs().len(), 1);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_comment_survives_transient_head_lookup() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&github)
            .await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
                .with_github(deps.clone()),
        );
        for status in [StatusCode::ACCEPTED, StatusCode::OK] {
            let request = followup_request(&deps.webhook_secret, "comment", "retry-head");
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
        wait_for_watch_exit(&deps).await;
        let jobs = dispatcher.jobs();
        assert_eq!(jobs.len(), 1, "accepted comment must survive a 503 lookup");
        assert!(jobs.first().unwrap().force);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_dispatches_by_default_without_reading_ci() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        // An accepted delivery must survive a transient error while loading policy.
        Mock::given(method("GET"))
            .and(path("/repos/o/r/contents/.auto_review.yaml"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .expect(1)
            .mount(&github)
            .await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
                .with_github(deps.clone()),
        );
        for expected in [StatusCode::ACCEPTED, StatusCode::OK] {
            let mut delivery = opened_pr_request(&deps.webhook_secret);
            delivery
                .headers_mut()
                .insert(DELIVERY_HEADER, "same-delivery".parse().unwrap());
            assert_eq!(
                app.clone().oneshot(delivery).await.unwrap().status(),
                expected
            );
        }
        assert!(
            timeout(Duration::from_secs(2), async {
                while dispatcher.jobs().is_empty() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok(),
            "default automatic review should not wait for CI"
        );
        wait_for_watch_exit(&deps).await;
        assert_eq!(dispatcher.jobs().len(), 1);
        let requests = github.received_requests().await.unwrap();
        assert!(!requests
            .iter()
            .any(|request| request.url.path().contains("/commits/")
                || request.url.path().contains("/statuses/")));
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_does_not_dispatch_under_changed_queued_policy() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pull_request(&github, "deadbeef").await;
        let dispatcher = Arc::new(QueuedDispatcher::default());
        let deps = github_deps(&github.uri(), Arc::<QueuedDispatcher>::clone(&dispatcher));
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        assert_eq!(
            app.oneshot(opened_pr_request(&deps.webhook_secret))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        timeout(Duration::from_secs(2), dispatcher.queued.notified())
            .await
            .unwrap();
        mount_policy(
            &github,
            "automatic_review:\n  required_checks:\n    Test: pass\n",
        )
        .await;
        dispatcher.slot.notify_one();
        wait_for_watch_exit(&deps).await;
        assert!(
            dispatcher.seen.lock().unwrap().is_empty(),
            "queued work must not ignore a newly required check"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_rejects_stale_head_before_reading_ci() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pull_request(&github, "aaaa").await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let delivery = opened_pr_request(&deps.webhook_secret);
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        assert_eq!(
            app.oneshot(delivery).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        wait_for_watch_exit(&deps).await;
        assert!(dispatcher.jobs().is_empty());
        assert!(github
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| {
                !request.url.path().contains("/commits/")
                    && !request.url.path().contains("/statuses/")
            }));
    }

    #[tokio::test]
    async fn github_pr_webhook_skips_draft_by_default() {
        github_draft_case(None).await;
    }

    #[tokio::test]
    async fn github_pr_webhook_can_opt_in_to_draft_reviews() {
        github_draft_case(Some("github_automatic_review:\n  allow_drafts: true\n")).await;
    }

    #[tokio::test]
    async fn github_pr_webhook_honors_shared_policy_on_base_branch() {
        github_draft_case(Some("automatic_review:\n  allow_drafts: true\n")).await;
    }

    async fn github_draft_case(policy: Option<&str>) {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pr(&github, "deadbeef", true).await;
        if let Some(yaml) = policy {
            mount_policy(&github, yaml).await;
        }
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let delivery = pr_request_with_draft(&deps.webhook_secret, "opened", true);
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        assert_eq!(
            app.oneshot(delivery).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        wait_for_watch_exit(&deps).await;
        assert_eq!(!dispatcher.jobs().is_empty(), policy.is_some());
    }

    #[tokio::test]
    async fn github_pr_webhook_keeps_ready_event_during_draft_read() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        let reads = Arc::new(AtomicUsize::new(0));
        let pr_reads = Arc::clone(&reads);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(move |_: &MockRequest| {
                if pr_reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    pr_response("deadbeef", true).set_delay(Duration::from_millis(350))
                } else {
                    pr_response("deadbeef", false)
                }
            })
            .mount(&github)
            .await;
        let dispatcher = RecordingDispatcher::new();
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        let app = build_router(
            AppState::new("unused", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        let draft = pr_request_with_draft(&deps.webhook_secret, "opened", true);
        assert_eq!(
            app.clone().oneshot(draft).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        wait_until_at_least(&reads, 1).await;
        let delivery = pr_request(&deps.webhook_secret, "ready_for_review");
        assert_eq!(
            app.oneshot(delivery).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        wait_for_watch_exit(&deps).await;
        assert_eq!(
            dispatcher.jobs().len(),
            1,
            "the ready event should not be dropped"
        );
    }

    #[tokio::test]
    async fn github_pr_webhook_waits_for_pending_and_failing_merge_checks() {
        github_pr_webhook_waits_for_checks_case(true, false).await;
    }

    #[tokio::test]
    async fn github_pr_webhook_preserves_an_existing_review_status() {
        github_pr_webhook_waits_for_checks_case(false, true).await;
    }

    #[expect(
        clippy::cognitive_complexity,
        clippy::too_many_lines,
        reason = "Keep the test's PR/check timeline together"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn github_pr_webhook_waits_for_checks_case(with_merge_checks: bool, prior_status: bool) {
        let no_checks: usize = 0;
        let one_check: usize = 1;
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        if with_merge_checks {
            mount_policy(
                &github,
                "automatic_review:\n  required_checks:\n    Test: pass\n    Coverage: complete\n",
            )
            .await;
        } else {
            mount_required_ci(&github).await;
        }
        let review_status = Arc::new(AtomicUsize::new(if prior_status { 2 } else { 0 }));
        mount_review_status(&github, &review_status).await;
        let check_round = Arc::new(AtomicUsize::new(0));
        let current_merge_round = Arc::new(AtomicUsize::new(0));
        if with_merge_checks {
            let merge_round = Arc::clone(&check_round);
            Mock::given(method("GET"))
                .and(path("/repos/o/r/pulls/42"))
                .respond_with(move |_: &MockRequest| {
                    // The base advances after the original merge check fails.
                    let merge_sha = if merge_round.load(Ordering::SeqCst) < 2 {
                        "abc123"
                    } else {
                        "abc456"
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "number": PR_NUMBER, "title": "Review me", "body": null,
                        "draft": false, "state": "open", "merge_commit_sha": merge_sha,
                        "head": {"ref": "topic", "sha": "deadbeef"},
                        "base": {"ref": "main", "sha": "cafef00d"}
                    }))
                })
                .mount(&github)
                .await;
            let counter = Arc::clone(&check_round);
            Mock::given(method("GET"))
                .and(path("/repos/o/r/commits/abc123/check-runs"))
                .respond_with(move |_: &MockRequest| {
                    let (status, conclusion) = match counter.fetch_add(1, Ordering::SeqCst) {
                        0 => ("in_progress", None),
                        1 => ("completed", Some("failure")),
                        _ => ("completed", Some("neutral")),
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "total_count": one_check, "check_runs": [{"name": "Test", "status": status, "conclusion": conclusion}]
                    }))
                })
                .mount(&github)
                .await;
            let current_round = Arc::clone(&current_merge_round);
            Mock::given(method("GET"))
                .and(path("/repos/o/r/commits/abc456/check-runs"))
                .respond_with(move |_: &MockRequest| {
                    let checks = if current_round.fetch_add(1, Ordering::SeqCst) == 0 {
                        serde_json::json!([{"name": "Unrelated", "status": "in_progress"}])
                    } else {
                        serde_json::json!([{"name": "Test", "status": "completed", "conclusion": "neutral"}])
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"total_count": one_check, "check_runs": checks}))
                })
                .mount(&github)
                .await;
            Mock::given(method("GET"))
                .and(path("/repos/o/r/commits/abc123/statuses"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"state": "failure", "context": "auto_review", "creator": {"login": "auto-review[bot]"}},
                    {"state": "failure", "context": "Coverage"}
                ])))
                .mount(&github)
                .await;
        } else {
            mount_pull_request(&github, "deadbeef").await;
        }
        for (route, response) in [
            (
                "/repos/o/r/commits/abc456/statuses",
                serde_json::json!([
                    {"state": "failure", "context": "Coverage"}
                ]),
            ),
            (
                "/repos/o/r/commits/deadbeef/check-runs",
                if with_merge_checks {
                    serde_json::json!({"total_count": no_checks, "check_runs": []})
                } else {
                    serde_json::json!({"total_count": one_check, "check_runs": [{"name": "Test", "status": "completed", "conclusion": "skipped"}]})
                },
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .mount(&github)
                .await;
        }
        let dispatcher = RecordingDispatcher::new();
        let mut key = [0; 32];
        getrandom::fill(&mut key).unwrap();
        let secret = hex::encode(key);
        let deps = GitHubDeps::new(
            secret.as_str(),
            app_host(&github.uri()),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        )
        .with_bot_identity("auto-review[bot]", "auto-review");
        let app = build_router(
            AppState::new("forgejo-secret", Arc::new(NoOpDispatcher)).with_github(deps),
        );
        let request = if with_merge_checks {
            followup_request(&secret, "reply", "gated-reply")
        } else {
            opened_pr_request(&secret)
        };
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(
            timeout(Duration::from_secs(2), async {
                while dispatcher.jobs().is_empty() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok(),
            "signed PR should dispatch once GitHub checks allow review"
        );
        let requests = github.received_requests().await.unwrap();
        assert_wait_status(&requests, prior_status);
        let jobs = dispatcher.jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs.first().unwrap().head_sha, "deadbeef");
        assert_eq!(jobs.first().unwrap().force, with_merge_checks);
        assert_eq!(
            check_round.load(Ordering::SeqCst),
            if with_merge_checks { 2 } else { 0 }
        );
        assert_eq!(
            current_merge_round.load(Ordering::SeqCst),
            if with_merge_checks { 3 } else { 0 }
        );
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    fn assert_wait_status(requests: &[MockRequest], prior_status: bool) {
        let status_write = requests.iter().enumerate().find(|&(_, request)| {
            request.method.as_str() == "POST"
                && request.url.path() == "/repos/o/r/statuses/deadbeef"
        });
        if prior_status {
            assert!(status_write.is_none(), "do not replace an existing status");
            return;
        }
        assert!(
            status_write.is_some(),
            "GitHub should show that auto_review is waiting for CI"
        );
        let (position, write) = status_write.unwrap();
        let body: serde_json::Value = write.body_json().unwrap();
        assert_eq!(body.get("state").unwrap(), "pending");
        assert_eq!(body.get("context").unwrap(), "auto_review");
        assert_eq!(
            body.get("description").unwrap(),
            "auto_review waiting for CI"
        );
        let first_check = requests
            .iter()
            .position(|request| request.url.path().ends_with("/check-runs"))
            .unwrap();
        assert!(position < first_check, "publish pending before polling CI");
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The HMAC fixture must accept the test signing key"
    )]
    fn sign(secret: &str, body: &[u8]) -> String {
        use hmac::{Hmac, KeyInit as _, Mac as _};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    fn github_request(event: &str, body: &[u8], signature: Option<&str>) -> Request<Body> {
        let mut req = Request::post("/webhooks/github")
            .header("x-github-event", event)
            .header("x-github-delivery", "delivery-1")
            .header("content-type", "application/json");
        if let Some(signature_value) = signature {
            req = req.header("x-hub-signature-256", signature_value);
        }
        req.body(Body::from(body.to_vec())).unwrap()
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    fn issue_comment_payload(body: &str, sender: &str, sender_type: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "created",
            "issue": {"number": 42, "pull_request": {"url": "https://api.github.com/repos/o/r/pulls/42"}},
            "comment": {"id": 555, "body": body, "user": {"login": sender, "type": sender_type}},
            "repository": {"name": "r", "full_name": "o/r", "owner": {"login": "o", "type": "User"}},
            "sender": {"login": sender, "type": sender_type},
            "installation": {"id": 42}
        }))
        .unwrap()
    }

    fn state_with_github(base: &str) -> AppState {
        AppState::new("forgejo-secret", Arc::new(NoOpDispatcher))
            .with_github(github_deps(base, Arc::new(NoOpDispatcher)))
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn forgejo_webhook_is_not_found_in_github_only_gateway() {
        // GitHub-only deployments have no Forgejo webhook secret. An empty
        // HMAC key must never verify a forged Forgejo delivery.
        let app = build_router(
            AppState::new("", Arc::new(NoOpDispatcher))
                .with_github(github_deps("http://127.0.0.1:9", Arc::new(NoOpDispatcher))),
        );
        let body = br#"{"zen":"hi"}"#;
        let empty_key_signature = {
            use hmac::{Hmac, KeyInit as _, Mac as _};
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"").unwrap();
            mac.update(body);
            hex::encode(mac.finalize().into_bytes())
        };

        let resp = app
            .oneshot(
                Request::post("/webhooks/forgejo")
                    .header("x-forgejo-event", "ping")
                    .header("x-forgejo-signature", empty_key_signature)
                    .body(Body::from(body.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn github_webhook_is_not_found_with_an_empty_secret() {
        let mut github = github_deps("http://127.0.0.1:9", Arc::new(NoOpDispatcher));
        github.webhook_secret = Arc::new(String::new());
        let app = build_router(
            AppState::new("forgejo-secret", Arc::new(NoOpDispatcher)).with_github(github),
        );
        let response = app
            .oneshot(github_request("ping", br#"{"zen":"hi"}"#, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn github_webhook_is_not_found_when_github_is_not_configured() {
        let app = build_router(AppState::new("forgejo-secret", Arc::new(NoOpDispatcher)));
        let body = br#"{"zen":"hi"}"#;

        let resp = app
            .oneshot(github_request(
                "ping",
                body,
                Some(&sign("github-secret", body)),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn github_webhook_rejects_missing_or_mismatched_signature() {
        let state = state_with_github("http://127.0.0.1:9");
        let metrics = Arc::clone(&state.metrics);
        let app = build_router(state);
        let body = br#"{"zen":"hi"}"#;

        let missing = app
            .clone()
            .oneshot(github_request("ping", body, None))
            .await
            .unwrap();
        // A Forgejo-secret signature must not verify on the GitHub route.
        let wrong_secret = app
            .oneshot(github_request(
                "ping",
                body,
                Some(&sign("forgejo-secret", body)),
            ))
            .await
            .unwrap();

        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(wrong_secret.status(), StatusCode::UNAUTHORIZED);
        assert!(metrics
            .render()
            .contains("auto_review_webhook_signature_failures_total 2\n"));
    }

    #[tokio::test]
    async fn github_webhook_answers_signed_ping() {
        let app = build_router(state_with_github("http://127.0.0.1:9"));
        let body = br#"{"zen":"hi"}"#;

        let resp = app
            .oneshot(github_request(
                "ping",
                body,
                Some(&sign("github-secret", body)),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn github_webhook_ignores_bot_authored_mentions() {
        let state = state_with_github("http://127.0.0.1:9");
        let metrics = Arc::clone(&state.metrics);
        let app = build_router(state);
        let body = issue_comment_payload("@auto-review help", "other-bot[bot]", "Bot");

        let resp = app
            .oneshot(github_request(
                "issue_comment",
                &body,
                Some(&sign("github-secret", &body)),
            ))
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(metrics
            .render()
            .contains("auto_review_chat_commands_received_total 0\n"));
    }

    #[tokio::test]
    async fn github_webhook_admits_followup_and_chat_from_one_delivery() {
        assert_chat_comment_jobs("mention", &[], "auto_review chat commands").await;
        assert_chat_comment_jobs(
            "question",
            &[r#"{"intent":"question"}"#, "The title changed."],
            "The title changed.",
        )
        .await;
    }

    #[tokio::test]
    async fn signed_github_re_review_dispatches_exactly_one_job() {
        for kind in ["re-review", "re-review-reply"] {
            assert_chat_comment_jobs(kind, &[], "Queued a forced review").await;
        }
    }

    #[tokio::test]
    async fn signed_github_classified_re_review_dispatches_exactly_one_job() {
        for kind in ["classified", "classified-reply"] {
            assert_chat_comment_jobs(
                kind,
                &[r#"{"intent":"re_review"}"#],
                "Queued a forced review",
            )
            .await;
        }
    }

    async fn mount_reply_parent_with_one_transient_failure(
        github: &MockServer,
    ) -> Arc<AtomicUsize> {
        let parent_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&parent_reads);
        let parent = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": REVIEW_PARENT_ID,
            "user": {"login": "auto-review[bot]", "type": "Bot"},
            "pull_request_url": format!("{}/repos/o/r/pulls/42", github.uri())
        }));
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/comments/123"))
            .and(header("authorization", "Bearer ghs_installation"))
            .respond_with(move |_: &MockRequest| {
                if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                    return ResponseTemplate::new(503);
                }
                parent.clone()
            })
            .expect(3)
            .mount(github)
            .await;
        parent_reads
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The signed reply fixtures must be accepted"
    )]
    async fn signed_github_owned_thread_replies_keep_working_after_return_to_draft() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_policy(&github, "automatic_review:\n  allow_drafts: false\n").await;
        let draft = Arc::new(AtomicBool::new(false));
        let pr_draft = Arc::clone(&draft);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(move |_: &MockRequest| {
                pr_response("deadbeef", pr_draft.load(Ordering::SeqCst))
            })
            .mount(&github)
            .await;
        let parent_reads = mount_reply_parent_with_one_transient_failure(&github).await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/issues/42/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": COMMENT_ID})),
            )
            .expect(2)
            .mount(&github)
            .await;

        let dispatcher = RecordingDispatcher::new();
        let provider = Arc::new(ScriptedProvider::new(vec![
            r#"{"intent":"question"}"#,
            "Ready answer.",
            r#"{"intent":"question"}"#,
            "Draft answer.",
        ]));
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        )
        .with_bot_identity("auto-review[bot]", "auto-review")
        .with_chat(crate::GitHubChatDeps {
            llm: Arc::new(ar_llm::Router::new().with(
                ar_llm::ModelTier::Cheap,
                Arc::<ScriptedProvider>::clone(&provider),
            )),
            learnings: Arc::new(ar_index::InMemoryLearningsStore::new()),
        });
        let app = build_router(
            AppState::new("forgejo-secret", Arc::new(NoOpDispatcher))
                .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
                .with_github(deps.clone()),
        );

        for (is_draft, delivery, expected) in [
            (false, "ready-reply", "Ready answer."),
            (true, "draft-reply", "Draft answer."),
        ] {
            draft.store(is_draft, Ordering::SeqCst);
            let transient_failure = if is_draft {
                let request = followup_request(&deps.webhook_secret, "reply", delivery);
                let response = app.clone().oneshot(request).await.unwrap();
                wait_until_at_least(&parent_reads, 2).await;
                Some(response.status())
            } else {
                None
            };
            let retry = followup_request(&deps.webhook_secret, "reply", delivery);
            let accepted_status = app.clone().oneshot(retry).await.unwrap().status();
            assert!(
                timeout(Duration::from_secs(2), async {
                    loop {
                        let requests = github.received_requests().await.unwrap();
                        if requests.iter().any(|request| {
                            request.url.path() == "/repos/o/r/issues/42/comments"
                                && request.body_json::<serde_json::Value>().is_ok_and(|body| {
                                    body.get("body").and_then(serde_json::Value::as_str)
                                        == Some(expected)
                                })
                        }) {
                            break;
                        }
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .is_ok(),
                "expected the plain reply to receive {expected:?}"
            );
            assert_eq!(
                transient_failure,
                is_draft.then_some(StatusCode::SERVICE_UNAVAILABLE)
            );
            assert_eq!(accepted_status, StatusCode::ACCEPTED);
            let duplicate = followup_request(&deps.webhook_secret, "reply", delivery);
            assert_eq!(
                app.clone().oneshot(duplicate).await.unwrap().status(),
                StatusCode::OK
            );
            wait_for_watch_exit(&deps).await;
            assert_eq!(dispatcher.jobs().len(), 1);
        }
        assert_eq!(provider.call_count(), 4);
        github.verify().await;
    }

    #[tokio::test]
    async fn signed_github_implicit_chat_requires_an_owned_parent_on_this_pr() {
        let github = MockServer::start().await;
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_pr(&github, "deadbeef", true).await;
        let parents: [(u64, &str, &str, &str, u64); 3] = [
            (124, "alice", "User", "r", 42),
            (125, "auto-review[bot]", "Bot", "r", 43),
            (126, "auto-review[bot]", "Bot", "other-repository", 42),
        ];
        for (id, login, account_type, repo, pull) in parents {
            Mock::given(method("GET"))
                .and(path(format!("/repos/o/r/pulls/comments/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "user": {"login": login, "type": account_type},
                    "pull_request_url": format!("{}/repos/o/{repo}/pulls/{pull}", github.uri())
                })))
                .expect(1)
                .mount(&github)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/comments/127"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&github)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/comments/123"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&github)
            .await;
        let dispatcher = RecordingDispatcher::new();
        let provider = Arc::new(ScriptedProvider::new(vec![r#"{"intent":"question"}"#]));
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        )
        .with_bot_identity("auto-review[bot]", "auto-review")
        .with_chat(crate::GitHubChatDeps {
            llm: Arc::new(ar_llm::Router::new().with(
                ar_llm::ModelTier::Cheap,
                Arc::<ScriptedProvider>::clone(&provider),
            )),
            learnings: Arc::new(ar_index::InMemoryLearningsStore::new()),
        });
        let app = build_router(
            AppState::new("forgejo-secret", Arc::new(NoOpDispatcher)).with_github(deps.clone()),
        );
        for kind in [
            "reply-to-human",
            "reply-on-other-pr",
            "reply-in-other-repository",
            "reply-to-deleted-comment",
            "bot-reply",
        ] {
            let request = followup_request(&deps.webhook_secret, kind, kind);
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::ACCEPTED
            );
            wait_for_watch_exit(&deps).await;
        }
        assert_eq!(provider.call_count(), 0);
        assert!(dispatcher.jobs().is_empty());
        github.verify().await;
    }

    #[tokio::test]
    async fn signed_github_draft_re_reviews_obey_trusted_admission() {
        for (kind, script) in [
            ("re-review-root", [].as_slice()),
            ("re-review", [].as_slice()),
            ("classified-reply", [r#"{"intent":"re_review"}"#].as_slice()),
        ] {
            for allow in [true, false] {
                assert_chat_comment_jobs_with_draft(kind, script, "review", Some(allow)).await;
            }
        }
    }

    #[tokio::test]
    async fn signed_github_re_review_honors_initial_route() {
        for kind in ["draft-to-ready", "ready-to-draft", "unavailable-to-ready"] {
            assert_chat_comment_jobs(kind, &[], "review").await;
        }
    }

    async fn assert_chat_comment_jobs(kind: &str, script: &[&str], reply: &str) {
        assert_chat_comment_jobs_with_draft(kind, script, reply, None).await;
    }

    async fn mount_chat_comment_pr(github: &MockServer, kind: &str, draft_allowed: Option<bool>) {
        let first = match kind {
            "draft-to-ready" => Some(pr_response("deadbeef", true)),
            "ready-to-draft" => Some(pr_response("deadbeef", false)),
            "unavailable-to-ready" => Some(ResponseTemplate::new(503)),
            _ => None,
        };
        if let Some(response) = first {
            Mock::given(method("GET"))
                .and(path("/repos/o/r/pulls/42"))
                .respond_with(response)
                .up_to_n_times(1)
                .with_priority(1)
                .mount(github)
                .await;
        }
        mount_pr(
            github,
            "deadbeef",
            draft_allowed.is_some() || kind == "ready-to-draft",
        )
        .await;
        if let Some(allow) = draft_allowed {
            mount_policy(
                github,
                &format!("automatic_review:\n  allow_drafts: {allow}\n"),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/repos/o/r/contents/.auto_review.yaml"))
                .and(query_param("ref", "topic"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string("automatic_review:\n  allow_drafts: true\n"),
                )
                .expect(0)
                .mount(github)
                .await;
        }
    }

    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn assert_chat_comment_jobs_with_draft(
        kind: &str,
        script: &[&str],
        reply: &str,
        draft_allowed: Option<bool>,
    ) {
        let github = MockServer::start().await;
        // No /repos/o/r/installation mock: the webhook's installation id
        // must be used directly.
        mount_installation_token(&github, INSTALLATION_ID).await;
        mount_chat_comment_pr(&github, kind, draft_allowed).await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/issues/42/comments"))
            .and(header("authorization", "Bearer ghs_installation"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": COMMENT_ID})),
            )
            .expect(1)
            .mount(&github)
            .await;
        let dispatcher = RecordingDispatcher::new();
        let provider = Arc::new(ScriptedProvider::new(script.to_vec()));
        let deps = github_deps(
            &github.uri(),
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        )
        .with_chat(crate::GitHubChatDeps {
            llm: Arc::new(ar_llm::Router::new().with(
                ar_llm::ModelTier::Cheap,
                Arc::<ScriptedProvider>::clone(&provider),
            )),
            learnings: Arc::new(ar_index::InMemoryLearningsStore::new()),
        });
        let state = AppState::new("forgejo-secret", Arc::new(NoOpDispatcher))
            .with_webhook_dedup(Arc::new(RecentDeliveries::new(8)))
            .with_github(deps.clone());
        let metrics = Arc::clone(&state.metrics);
        let app = build_router(state);
        for status in [StatusCode::ACCEPTED, StatusCode::OK] {
            let event = if kind.contains("-to-") {
                "re-review"
            } else {
                kind
            };
            let request = followup_request(&deps.webhook_secret, event, "chat-comment");
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
        let posted = wait_for_request(&github, "/repos/o/r/issues/42/comments").await;
        assert!(posted, "expected a PR conversation comment");
        wait_for_watch_exit(&deps).await;
        let expected_jobs = usize::from(draft_allowed != Some(false));
        let jobs = dispatcher.jobs();
        assert_eq!(
            jobs.len(),
            expected_jobs,
            "{kind}, draft admission: {draft_allowed:?}"
        );
        assert!(jobs
            .iter()
            .all(|job| job.force && job.head_sha == "deadbeef"));
        if kind.contains("-to-") {
            // Automatic admission captures the base SHA; only direct chat
            // can submit a job without it.
            let job = jobs.first().unwrap();
            assert_eq!(job.base_sha.is_none(), kind == "ready-to-draft", "{kind}");
        }
        assert_eq!(provider.call_count(), script.len());
        assert!(
            github
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(
                    |request| request.url.path() == "/repos/o/r/issues/42/comments"
                        && request
                            .body_json::<serde_json::Value>()
                            .unwrap()
                            .get("body")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|body| body.contains(reply))
                ),
            "expected reply containing {reply:?}"
        );
        assert!(metrics
            .render()
            .contains("auto_review_chat_commands_received_total 1\n"));
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "Constructing and sending the GitHub webhook fixture must succeed"
    )]
    async fn readyz_probes_github_app_authentication() {
        let github = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": APP_ID,
                "slug": "auto-review"
            })))
            .mount(&github)
            .await;
        let probe = Arc::new(crate::ReadinessProbe::github_with_ttl(
            app_host(&github.uri()),
            Duration::from_secs(60),
        ));
        let app = build_router(AppState::new("", Arc::new(NoOpDispatcher)).with_readiness(probe));

        let resp = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("github reachable"));
    }

    async fn wait_for_request(server: &MockServer, request_path: &str) -> bool {
        let first_attempt: i32 = 0;
        let attempt_limit: i32 = 100;
        for _ in first_attempt..attempt_limit {
            let seen = server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .any(|req| req.url.path() == request_path);
            if seen {
                return true;
            }
            sleep(Duration::from_millis(20)).await;
        }
        false
    }
}
