use crate::dedup::CheckResult;
use crate::forgejo_review;
use crate::forgejo_submissions::{Progress, Submissions};
use crate::hmac::{verify, HmacError};
use crate::poller::{claim_chat_route, finish_chat_route, ChatClaim};
use crate::{AppState, ForgejoDeps};
use alloc::sync::Arc;
use ar_chat::{parse_chat_command, ChatCommand, ChatContext, ChatHandler};
use ar_forge::PullRequestSummary;
use ar_forgejo::webhook::{Comment, Issue, Repository};
use ar_forgejo::{Client, IssueCommentAction, PullRequestAction, PullRequestEvent};
use ar_index::findings::FindingPr;
use ar_orchestrator::dispatcher::PreparedReview;
use ar_orchestrator::review_history::PrKey;
use ar_orchestrator::ReviewJob;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use core::future::Future;
use core::time::Duration;
use serde::{de::IgnoredAny, Deserialize};
use subtle::ConstantTimeEq as _;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::timeout;

/// Forgejo's HMAC signature header.
const SIG_HEADER: &str = "x-forgejo-signature";
/// Legacy Gitea-compatible signature header.
const FALLBACK_SIG_HEADER: &str = "x-gitea-signature";
/// Forgejo's event type header.
const EVENT_HEADER: &str = "x-forgejo-event";
/// Legacy Gitea-compatible event type header.
const FALLBACK_EVENT_HEADER: &str = "x-gitea-event";
/// Detailed event type disambiguating comment deliveries from submitted reviews.
const EVENT_TYPE_HEADER: &str = "x-forgejo-event-type";
/// Legacy Gitea-compatible detailed event type.
const FALLBACK_EVENT_TYPE_HEADER: &str = "x-gitea-event-type";
/// Forgejo's delivery identifier header.
const DELIVERY_HEADER: &str = "x-forgejo-delivery";
/// Legacy Gitea-compatible delivery identifier header.
const FALLBACK_DELIVERY_HEADER: &str = "x-gitea-delivery";

/// Why a signed PR candidate could not be scheduled.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
#[derive(Clone, Copy)]
pub(crate) enum CandidateRejection {
    /// The delivery was already recorded.
    Duplicate,
    /// The watch queue cannot fit this revision.
    Full,
}

impl CandidateRejection {
    /// Claim a delivery before queueing its watch.
    pub(crate) async fn check_duplicate(duplicate: impl Future<Output = bool>) -> Result<(), Self> {
        if duplicate.await {
            return Err(Self::Duplicate);
        }
        Ok(())
    }
}

/// The only edit fields that can materially change review context.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
#[derive(Deserialize)]
pub(crate) struct ReviewEdits {
    /// Description change, if present.
    body: Option<PreviousValue>,
    /// Title change, if present.
    title: Option<PreviousValue>,
}

/// Detect a changed field without reading its old value.
#[derive(Deserialize)]
struct PreviousValue {
    /// GitHub can send a null previous body. Only field presence matters.
    #[serde(rename = "from")]
    _from: IgnoredAny,
}

impl ReviewEdits {
    /// Whether the delivery changes review context.
    pub(crate) const fn affects_review(&self) -> bool {
        self.body.is_some() || self.title.is_some()
    }
}

/// Forgejo actor fields used to exclude automated follow-ups.
#[derive(Deserialize)]
struct CommentSender {
    /// Bot marker on newer servers.
    #[serde(default)]
    is_bot: bool,
    /// Login used to identify the configured bot on older servers.
    login: String,
}

/// Native Forgejo PR comments can use `is_pull`; older issue comments use the issue marker.
#[derive(Deserialize)]
struct CommentEvent {
    /// Determines whether this is a new comment.
    action: IssueCommentAction,
    /// Comment used for both normal discussion and mention commands.
    comment: Comment,
    /// Native flag indicating PR discussion.
    #[serde(default)]
    is_pull: bool,
    /// PR number and legacy PR marker.
    issue: Issue,
    /// Target repository, even on a fork PR.
    repository: Repository,
    /// Actor responsible for the event.
    sender: CommentSender,
}

/// Additional payload fields required when a Forgejo PR is edited.
#[derive(Deserialize)]
struct ForgejoEdit {
    /// Changed fields, if reported by the server.
    changes: Option<ReviewEdits>,
    /// Actor responsible for editing the PR.
    sender: CommentSender,
}

/// Repository host selected by the CI review request.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum CiProvider {
    /// Omitted provider keeps the original Forgejo-only request contract.
    #[default]
    Forgejo,
    /// Route the request to the GitHub App host.
    Github,
}

/// Payload identifying the pull request and head to review.
#[derive(Deserialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "Preserve the order of missing-field errors returned by deserialization"
)]
struct CiReviewRequest {
    /// Host to use when fetching and dispatching the review.
    #[serde(default)]
    provider: CiProvider,
    /// Repository owner.
    owner: String,
    /// Repository name.
    repo: String,
    /// Pull request number within the repository.
    pr_number: u64,
    /// Commit SHA that CI checked.
    head_sha: String,
    /// Whether to force a review.
    #[serde(default)]
    force: bool,
}

/// Top-level webhook handler.
///
/// 1. HMAC-verifies the body against the configured secret.
/// 2. Dispatches by `X-Forgejo-Event`.
/// 3. For `pull_request`, defers admission to the trusted repository policy.
#[inline]
pub async fn handle(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    // GitHub-only gateways run without a Forgejo webhook secret. HMAC
    // accepts an empty key, so refuse the route outright rather than
    // verifying signatures anyone could compute.
    if state.webhook_secret.is_empty() {
        return reject(StatusCode::NOT_FOUND, "forgejo webhooks not configured");
    }

    // Global throttle (T7 mitigation). Checked before HMAC verify so
    // a flood of unsigned junk can't burn CPU on signature math.
    // Operators leave this unconfigured by default; main.rs wires it
    // when AR_WEBHOOK_RATE_PER_SEC is set.
    if let Some(bucket) = state.webhook_rate_limit.as_ref() {
        if !bucket.try_take() {
            state.metrics.record_rate_limited();
            return reject(StatusCode::TOO_MANY_REQUESTS, "rate limit");
        }
    }

    let Some(sig) = headers
        .get(SIG_HEADER)
        .or_else(|| headers.get(FALLBACK_SIG_HEADER))
        .and_then(|value| value.to_str().ok())
    else {
        state.metrics.record_signature_failure();
        return reject(StatusCode::UNAUTHORIZED, "missing signature");
    };

    if let Err(error) = verify(&state.webhook_secret, &body, sig) {
        state.metrics.record_signature_failure();
        let status = match error {
            HmacError::Mismatch => StatusCode::UNAUTHORIZED,
            HmacError::Missing | HmacError::NotHex => StatusCode::BAD_REQUEST,
            HmacError::InvalidSecret => StatusCode::INTERNAL_SERVER_ERROR,
        };
        return reject(status, &format!("signature: {error}"));
    }

    let event = headers
        .get(EVENT_HEADER)
        .or_else(|| headers.get(FALLBACK_EVENT_HEADER))
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    state.metrics.record_event(event);

    let delivery_id = headers
        .get(DELIVERY_HEADER)
        .or_else(|| headers.get(FALLBACK_DELIVERY_HEADER))
        .and_then(|value| value.to_str().ok());
    let event_type = headers
        .get(EVENT_TYPE_HEADER)
        .or_else(|| headers.get(FALLBACK_EVENT_TYPE_HEADER))
        .and_then(|value| value.to_str().ok());
    if matches!(
        (event, event_type),
        ("pull_request_comment", Some("pull_request_review_comment"))
            | (
                "pull_request_approved",
                Some("pull_request_review_approved")
            )
            | (
                "pull_request_rejected",
                Some("pull_request_review_rejected")
            )
    ) {
        return process_forgejo_review(&state, &body).await;
    }
    if matches!(event, "issue_comment" | "pull_request_comment") {
        return handle_issue_comment(&state, &body, delivery_id).await;
    }
    if event == "pull_request" {
        return handle_pull_request(&state, &body, delivery_id).await;
    }
    if is_duplicate(&state, delivery_id).await {
        return (StatusCode::OK, "duplicate").into_response();
    }

    match event {
        "ping" => (StatusCode::OK, "pong").into_response(),
        other => {
            tracing::debug!(event = other, "ignoring webhook event");
            (StatusCode::ACCEPTED, "").into_response()
        }
    }
}

/// A submitted review can publish pending replies. Treat it as a wakeup only:
/// reconciliation independently fetches and evaluates the actual owned threads.
async fn process_forgejo_review(state: &AppState, body: &[u8]) -> Response {
    #[derive(Deserialize)]
    struct Submission {
        action: String,
        sender: CommentSender,
    }
    let (Ok(submission), Ok(pr), Some(forgejo)) = (
        serde_json::from_slice::<Submission>(body),
        serde_json::from_slice::<PullRequestEvent>(body),
        state.forgejo.as_ref(),
    ) else {
        return (StatusCode::ACCEPTED, "").into_response();
    };
    if submission.action != "reviewed"
        || submission.sender.is_bot
        || is_bot_self(&submission.sender.login, &state.bot_login)
    {
        return (StatusCode::ACCEPTED, "").into_response();
    }
    let owner = pr.repository.owner.login;
    let repo = pr.repository.name;
    if !is_safe_repo_path_segment(&owner) || !is_safe_repo_path_segment(&repo) {
        return (StatusCode::ACCEPTED, "").into_response();
    }
    let Some(_permit) = forgejo.review_candidates.reserve_submission_scan() else {
        return reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "Forgejo review inventory queue is full",
        );
    };
    let inventory = forgejo
        .host
        .review_submission_inventory(&owner, &repo, pr.number);
    let Ok(Ok(reviews)) = timeout(Duration::from_secs(5), inventory).await else {
        return reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "Forgejo review inventory unavailable",
        );
    };
    let key = PrKey {
        owner: owner.to_ascii_lowercase(),
        repo: repo.to_ascii_lowercase(),
        pr_number: pr.number,
    };
    // Forgejo replays change UUIDs and the signed body has no review ID.
    // Checkpoint a complete inventory without matching a row to this delivery.
    let progress = async {
        let store = forgejo
            .submissions
            .get_or_try_init(|| Submissions::open(None))
            .await?;
        store.observe(&key, &submission.sender.login, reviews).await
    }
    .await;
    match progress {
        Ok(Progress::Baseline) => (StatusCode::OK, "review inventory initialized").into_response(),
        Ok(Progress::New | Progress::Unchanged) => {
            // An unchanged replay may still be useful if an earlier wakeup is pending.
            forgejo_review::start_submission(state, forgejo, key).await;
            if matches!(progress, Ok(Progress::New)) {
                (StatusCode::ACCEPTED, "").into_response()
            } else {
                (StatusCode::OK, "no new reviews").into_response()
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not checkpoint Forgejo review inventory");
            reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "Forgejo review checkpoint unavailable",
            )
        }
    }
}

/// Claim the delivery and reserve a follow-up slot before resolving chat intent.
async fn admit_pr_comment(
    state: &AppState,
    forgejo: &ForgejoDeps,
    evt: &CommentEvent,
    automatic_follow_up: bool,
) -> Result<Option<OwnedSemaphorePermit>, CandidateRejection> {
    // Reserve queue capacity before recording any key so rejected comments can be retried.
    let follow_up_permit = if automatic_follow_up {
        Some(
            forgejo
                .review_candidates
                .reserve_comment()
                .ok_or(CandidateRejection::Full)?,
        )
    } else {
        None
    };
    // Native Forgejo replay uses a new delivery UUID. The comment identity
    // is the same for both a retry with the same UUID and a native replay.
    let comment_key = format!(
        "forgejo:follow-up:{}/{}/{}/{}",
        evt.repository.owner.login.to_ascii_lowercase(),
        evt.repository.name.to_ascii_lowercase(),
        evt.issue.number,
        evt.comment.id
    );
    CandidateRejection::check_duplicate(is_duplicate(state, Some(&comment_key))).await?;
    Ok(follow_up_permit)
}

/// Claim a delivery or a stable comment identity, using the configured backing.
async fn is_duplicate(state: &AppState, identity: Option<&str>) -> bool {
    let (Some(dedup), Some(key)) = (state.webhook_dedup.as_ref(), identity) else {
        return false;
    };
    match dedup.check_and_record(key).await {
        Ok(CheckResult::Duplicate) => {
            state.metrics.record_duplicate();
            true
        }
        Ok(CheckResult::FirstSight) => false,
        Err(error) => {
            // If storage is unavailable, prefer a possible duplicate to dropping a comment.
            tracing::warn!(%error, key, "dedup check failed; dispatching anyway");
            false
        }
    }
}

/// Schedules automatic follow-ups unless chat owns the re-review.
async fn handle_issue_comment(
    state: &AppState,
    body: &[u8],
    delivery_id: Option<&str>,
) -> Response {
    let evt: CommentEvent = match serde_json::from_slice(body) {
        Ok(event) => event,
        Err(error) => {
            state.metrics.record_payload_failure();
            return reject(StatusCode::BAD_REQUEST, &format!("payload decode: {error}"));
        }
    };
    // Edits, deletions, non-PR issue comments and bot comments do not trigger reviews or chat.
    let human_pr_creation = evt.action == IssueCommentAction::Created
        && (evt.is_pull || evt.issue.pull_request.is_some())
        && !evt.sender.is_bot
        && !is_bot_self(&evt.sender.login, &state.bot_login);
    let command = human_pr_creation.then(|| parse_chat_command(&evt.comment.body, &state.bot_name));
    let admission = match (human_pr_creation, state.forgejo.as_ref()) {
        (true, Some(forgejo)) => admit_pr_comment(state, forgejo, &evt, true).await,
        _ => CandidateRejection::check_duplicate(is_duplicate(state, delivery_id))
            .await
            .map(|()| None),
    };
    let reservation = match admission {
        Ok(permit) => permit,
        Err(error) => return candidate_response(Err(error), true),
    };
    let follow_up = reservation
        .zip(state.forgejo.as_ref())
        .map(|(permit, forgejo)| {
            let app = state.clone();
            let deps = forgejo.clone();
            let owner = evt.repository.owner.login.clone();
            let repo = evt.repository.name.clone();
            let number = evt.issue.number;
            move || forgejo_review::schedule_comment(&app, deps, owner, repo, number, permit)
        });
    match command.filter(|cmd| !matches!(cmd, ChatCommand::NotMentioned)) {
        Some(parsed) => route_comment_chat(state, evt, parsed, follow_up).await,
        None => {
            if let Some(schedule) = follow_up {
                schedule();
            }
        }
    }
    (StatusCode::ACCEPTED, "").into_response()
}

/// Make webhook and poller deduplication visible in debug logs.
fn log_chat_claim(claim: Option<&ChatClaim>, key: &PrKey, comment_id: u64) {
    if matches!(
        claim,
        Some(&(ChatClaim::Pending(_) | ChatClaim::SelectedReReview | ChatClaim::Skipped))
    ) {
        tracing::debug!(
            owner = %key.owner, repo = %key.repo, pr = key.pr_number, comment_id,
            "chat mention already claimed or below the poll watermark; skipping chat"
        );
    }
}

/// Classify once, including when the poller has already claimed chat execution.
async fn route_comment_chat(
    state: &AppState,
    evt: CommentEvent,
    command: ChatCommand,
    follow_up: Option<impl FnOnce() + Send + 'static>,
) {
    state.metrics.record_chat_command();
    let Some(chat) = state.chat.clone() else {
        if let Some(schedule) = follow_up {
            schedule();
        }
        state.metrics.record_chat_unconfigured();
        tracing::warn!(
            repo = %evt.repository.full_name,
            issue = evt.issue.number,
            ?command,
            "chat command received but ChatDeps not configured; ignoring"
        );
        return;
    };
    let key = PrKey {
        owner: evt.repository.owner.login,
        repo: evt.repository.name,
        pr_number: evt.issue.number,
    };
    let comment_id = evt.comment.id;
    let cursors = state.chat_comment_cursors.clone();
    let claim = if let Some(shared) = cursors.as_ref() {
        Some(claim_chat_route(shared, key.clone(), comment_id).await)
    } else {
        None
    };
    log_chat_claim(claim.as_ref(), &key, comment_id);
    let (owns_chat, route) = match claim {
        None => (true, None),
        Some(ChatClaim::Owned(route)) => (true, Some(route)),
        Some(ChatClaim::Pending(route)) if follow_up.is_some() => (false, Some(route)),
        Some(ChatClaim::Pending(_) | ChatClaim::SelectedReReview) => return,
        Some(ChatClaim::Skipped) => {
            if let Some(schedule) = follow_up {
                schedule();
            }
            return;
        }
    };

    let metrics = Arc::clone(&state.metrics);
    let findings = state.findings.clone();
    let commenter_login = evt.sender.login;
    let bot_login = Arc::clone(&state.bot_login);
    let cmd_for_log = format!("{command:?}");
    let dispatcher = Arc::clone(&state.dispatcher);
    tokio::spawn(async move {
        let handler = ChatHandler {
            findings: findings.as_deref(),
            host: chat.forgejo.as_ref(),
            llm: &chat.llm,
            learnings: chat.learnings.as_ref(),
            dispatcher: Some(dispatcher),
        };
        let ctx = ChatContext {
            source_comment_id: Some(comment_id),
            pr_author_login: None,
            owner: &key.owner,
            repo: &key.repo,
            issue_number: key.pr_number,
            commenter_login: &commenter_login,
            bot_login: &bot_login,
            reply_to_comment_id: None,
        };
        let local;
        let selected = if let Some(cell) = route.as_ref() {
            cell.get_or_init(|| handler.resolve_route(&ctx, &command))
                .await
        } else {
            local = handler.resolve_route(&ctx, &command).await;
            &local
        };
        let schedule_follow_up =
            if let (Some(shared), Some(cell)) = (cursors.as_ref(), route.as_ref()) {
                finish_chat_route(shared, &key, comment_id, cell, follow_up.is_some()).await
            } else {
                !selected.is_re_review() || selected.needs_automatic_admission()
            };
        if let Some(schedule) = follow_up.filter(|_| schedule_follow_up) {
            schedule();
        }
        if !owns_chat {
            return;
        }
        if let Err(error) = handler
            .handle_resolved_observed(ctx, command, selected, |verb| metrics.record_feedback(verb))
            .await
        {
            tracing::error!(
                owner = %key.owner, repo = %key.repo, issue = key.pr_number, %error,
                command = %cmd_for_log,
                "chat handler failed"
            );
        }
    });
}

/// Checks whether the sender is the configured bot account.
fn is_bot_self(sender_login: &str, bot_login: &str) -> bool {
    sender_login.eq_ignore_ascii_case(bot_login)
}

/// Authenticates CI review requests and dispatches reviews of matching PR heads.
#[inline]
pub async fn handle_ci_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(deps) = state.ci_review_endpoint.as_ref() else {
        return reject(StatusCode::NOT_FOUND, "ci review endpoint not configured");
    };

    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| {
            let expected = deps.action_token.as_bytes();
            let provided = token.as_bytes();
            expected.len() == provided.len() && expected.ct_eq(provided).into()
        });
    if !authorized {
        return reject(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let req: CiReviewRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(error) => return reject(StatusCode::BAD_REQUEST, &format!("payload decode: {error}")),
    };
    if !is_safe_repo_path_segment(&req.owner) || !is_safe_repo_path_segment(&req.repo) {
        return reject(StatusCode::BAD_REQUEST, "unsafe owner/repo path segment");
    }

    let host = match req.provider {
        CiProvider::Forgejo => {
            let Some(forgejo) = deps.forgejo.as_ref() else {
                return reject(StatusCode::NOT_FOUND, "forgejo provider not configured");
            };
            forgejo
        }
        CiProvider::Github => {
            if state.github.is_none() {
                return reject(StatusCode::NOT_FOUND, "github provider not configured");
            }
            return (
                StatusCode::ACCEPTED,
                "github reviews are triggered by webhooks",
            )
                .into_response();
        }
    };

    let Ok(pr) = host
        .get_pull_request(&req.owner, &req.repo, req.pr_number)
        .await
    else {
        return reject(StatusCode::BAD_GATEWAY, "fetch pull request failed");
    };

    if pr.head.sha != req.head_sha {
        return reject(StatusCode::CONFLICT, "stale head_sha");
    }
    if pr.draft || !pr.state.eq_ignore_ascii_case("open") {
        return reject(StatusCode::CONFLICT, "pull request is not reviewable");
    }
    let triggers = &state.forgejo_triggers;
    if triggers
        .load(host, &req.owner, &req.repo, &pr.base.ref_name)
        .await
        .veto_callback()
    {
        return (
            StatusCode::ACCEPTED,
            "forgejo reviews are triggered by webhooks",
        )
            .into_response();
    }

    let worker_host = Arc::clone(host);
    let worker_triggers = Arc::clone(triggers);
    let metrics = Arc::clone(&state.metrics);
    let key = PrKey {
        owner: req.owner.clone(),
        pr_number: req.pr_number,
        repo: req.repo.clone(),
    };
    state
        .dispatcher
        .dispatch_when_ready(
            key,
            Box::pin(async move {
                let job = prepare_ci_job(&worker_host, &worker_triggers, req).await;
                if job.is_some() {
                    metrics.record_job_dispatched();
                }
                job
            }),
        )
        .await;
    (StatusCode::ACCEPTED, "").into_response()
}

/// Revalidate a legacy callback after waiting for a review worker.
async fn prepare_ci_job(
    host: &Client,
    triggers: &forgejo_review::TriggerHistory,
    req: CiReviewRequest,
) -> Option<PreparedReview> {
    let pr: PullRequestSummary = host
        .get_pull_request(&req.owner, &req.repo, req.pr_number)
        .await
        .ok()?;
    if pr.head.sha != req.head_sha
        || pr.draft
        || !pr.state.eq_ignore_ascii_case("open")
        || triggers
            .load(host, &req.owner, &req.repo, &pr.base.ref_name)
            .await
            .veto_callback()
    {
        return None;
    }
    let job = ReviewJob {
        owner: req.owner,
        repo: req.repo,
        pr_number: req.pr_number,
        head_sha: req.head_sha,
        pr_title: pr.title.clone(),
        pr_body: pr.body.clone(),
        base_sha: Some(pr.base.sha.clone()),
        force: req.force,
    };
    Some(PreparedReview::new(job, pr))
}

/// Checks that a repository owner or name is safe as a single path segment.
#[inline]
#[must_use = "validate each segment before using it in a host request"]
pub fn is_safe_repo_path_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Lifecycle deliveries retain their existing acknowledgement on saturation.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
pub(crate) fn candidate_response(
    result: Result<(), CandidateRejection>,
    retry_on_full: bool,
) -> Response {
    match result {
        Ok(()) => (StatusCode::ACCEPTED, "").into_response(),
        Err(CandidateRejection::Duplicate) => (StatusCode::OK, "duplicate").into_response(),
        Err(CandidateRejection::Full) => {
            tracing::warn!("PR review candidate queue is full");
            if retry_on_full {
                return reject(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "PR review candidate queue is full",
                );
            }
            (StatusCode::ACCEPTED, "").into_response()
        }
    }
}

/// Acknowledge a signed PR delivery and schedule admission for lifecycle events.
async fn handle_pull_request(state: &AppState, body: &[u8], delivery_id: Option<&str>) -> Response {
    let parsed: Result<PullRequestEvent, _> = serde_json::from_slice(body);
    let admission = parsed.as_ref().ok().and_then(|evt| {
        Some((
            state.forgejo.as_ref()?,
            admission_trigger(evt.action, body, &state.bot_login)?,
        ))
    });
    let retry_on_full = matches!(admission, Some((_, forgejo_review::Trigger::FollowUp)));
    let duplicate = || is_duplicate(state, delivery_id);
    if !retry_on_full && duplicate().await {
        return (StatusCode::OK, "duplicate").into_response();
    }
    let evt = match parsed {
        Ok(event) => event,
        Err(error) => {
            state.metrics.record_payload_failure();
            return reject(StatusCode::BAD_REQUEST, &format!("payload decode: {error}"));
        }
    };
    if evt.action == PullRequestAction::Closed {
        return accept_close(
            state,
            "forgejo",
            evt.repository.owner.login,
            evt.repository.name,
            evt.number,
            evt.pull_request.head.sha,
            evt.pull_request.merged,
        );
    }
    if let Some((forgejo, trigger)) = admission {
        let result = forgejo_review::schedule(state, forgejo.clone(), evt, trigger, async {
            retry_on_full && duplicate().await
        })
        .await;
        return candidate_response(result, retry_on_full);
    }
    accept_without_review(&evt, &state.bot_login)
}

/// Only enqueue work here. Host and model calls run outside the request.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
pub(crate) fn accept_close(
    state: &AppState,
    provider: &str,
    owner: String,
    repo: String,
    pr_number: u64,
    head: String,
    merged: bool,
) -> Response {
    let Some(schedule) = state.outcomes.as_ref() else {
        return (StatusCode::ACCEPTED, "").into_response();
    };
    if is_safe_repo_path_segment(&owner)
        && is_safe_repo_path_segment(&repo)
        && !head.is_empty()
        && head.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        let key = FindingPr {
            provider: provider.to_owned(),
            owner,
            repo,
            pr_number,
        };
        if let Err(error) = schedule.try_send((key, head, if merged { "merged" } else { "closed" }))
        {
            let (skipped, sha, _) = error.into_inner();
            tracing::warn!(?skipped, %sha, "outcome queue unavailable, backfill with outcomes evaluate");
        }
    }
    (StatusCode::ACCEPTED, "").into_response()
}

/// Preserve acknowledgement and diagnostics when no automatic watch applies.
fn accept_without_review(evt: &PullRequestEvent, bot_login: &str) -> Response {
    if !is_actionable(evt, bot_login) {
        tracing::debug!(action = ?evt.action, "ignoring non-review-triggering action");
        return (StatusCode::ACCEPTED, "").into_response();
    }
    if evt.pull_request.draft {
        tracing::debug!(number = evt.number, "ignoring draft PR");
        return (StatusCode::ACCEPTED, "").into_response();
    }
    tracing::info!(
        repo = %evt.repository.full_name,
        number = evt.number,
        action = ?evt.action,
        head = %evt.pull_request.head.sha,
        "accepted PR webhook without dispatching review",
    );
    (StatusCode::ACCEPTED, "").into_response()
}

/// Identify candidate events and mark those that may restore same-head eligibility.
fn admission_trigger(
    action: PullRequestAction,
    body: &[u8],
    bot_login: &str,
) -> Option<forgejo_review::Trigger> {
    use forgejo_review::Trigger;
    match action {
        PullRequestAction::Opened | PullRequestAction::Synchronized => Some(Trigger::Push),
        PullRequestAction::ReadyForReview | PullRequestAction::Reopened => {
            Some(Trigger::Transition)
        }
        // A title edit also covers Forgejo's draft removal; live policy decides eligibility.
        PullRequestAction::Edited => {
            let edit: ForgejoEdit = serde_json::from_slice(body).ok()?;
            (!edit.sender.is_bot
                && !is_bot_self(&edit.sender.login, bot_login)
                && edit.changes.is_some_and(|changes| changes.affects_review()))
            .then_some(Trigger::FollowUp)
        }
        PullRequestAction::Assigned
        | PullRequestAction::Closed
        | PullRequestAction::Demilestoned
        | PullRequestAction::Labeled
        | PullRequestAction::Milestoned
        | PullRequestAction::Other
        | PullRequestAction::ReviewRequestRemoved
        | PullRequestAction::ReviewRequested
        | PullRequestAction::Unassigned
        | PullRequestAction::Unlabeled => None,
    }
}

/// Checks whether the PR action is relevant to the configured reviewer.
fn is_actionable(evt: &PullRequestEvent, bot_login: &str) -> bool {
    matches!(
        evt.action,
        PullRequestAction::Opened
            | PullRequestAction::Synchronized
            | PullRequestAction::Reopened
            | PullRequestAction::ReadyForReview,
    ) || (evt.action == PullRequestAction::ReviewRequested
        && evt.pull_request.state.as_deref() == Some("open")
        && evt
            .requested_reviewer
            .as_ref()
            .is_some_and(|reviewer| reviewer.login.eq_ignore_ascii_case(bot_login)))
}

/// Logs a rejected request and returns its status and message.
fn reject(status: StatusCode, msg: &str) -> Response {
    tracing::warn!(%status, msg, "rejecting webhook");
    (status, msg.to_owned()).into_response()
}

#[cfg(test)]
mod tests {
    #[path = "forgejo_review_cases.rs"]
    mod forgejo_review_cases;

    use super::*;
    use crate::build_router;
    use ::hmac::{Hmac, KeyInit as _, Mac as _};
    use alloc::sync::Arc;
    use ar_orchestrator::dispatcher::ReviewPreparation;
    use ar_orchestrator::{JobDispatcher, NoOpDispatcher};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use core::time::Duration;
    use http_body_util::BodyExt as _;
    use sha2::Sha256;
    use std::sync::Mutex;
    use tokio::sync::oneshot;
    use tower::ServiceExt as _;

    const PR_NUMBER: u64 = 42;

    type HmacSha256 = Hmac<Sha256>;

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

        async fn dispatch_when_ready_with_completion(
            &self,
            _key: PrKey,
            prepare: ReviewPreparation,
            complete: oneshot::Sender<()>,
        ) {
            if let Some(review) = prepare.await {
                self.dispatch(review.job).await;
                let _closed = complete.send(());
            }
        }
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The HMAC fixture must accept the test signing key"
    )]
    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn post_issue_comment(app: axum::Router, body: Vec<u8>) -> StatusCode {
        let sig = sign("s", &body);
        let req = Request::post("/webhooks/forgejo")
            .header("x-forgejo-event", "issue_comment")
            .header("x-forgejo-signature", sig)
            .body(Body::from(body))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    fn pr_payload(action: &str, draft: bool) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": action,
            "number": 7,
            "pull_request": {
                "number": 7,
                "title": "x",
                "body": "",
                "draft": draft,
                "user": {"login": "u", "id": 1},
                "head": {"ref": "t", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            },
            "repository": {
                "name": "r", "full_name": "o/r", "default_branch": "main",
                "owner": {"login": "o", "id": 99}
            },
            "sender": {"login": "u", "id": 1}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn hyphenated_bot_identity_default_recognizes_public_top_level_mentions() {
        let state = AppState::new("s", Arc::new(NoOpDispatcher));
        let metrics = Arc::clone(&state.metrics);
        let app = build_router(state);

        let status =
            post_issue_comment(app, comment_payload("created", "@auto-review help", "bob")).await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            metrics
                .render()
                .contains("auto_review_chat_commands_received_total 1\n"),
            "default gateway state must treat @auto-review as the public bot mention"
        );
    }

    #[tokio::test]
    async fn hyphenated_bot_identity_default_ignores_self_authored_top_level_comments() {
        let state = AppState::new("s", Arc::new(NoOpDispatcher));
        let metrics = Arc::clone(&state.metrics);
        let app = build_router(state);

        let status = post_issue_comment(
            app,
            comment_payload("created", "@auto_review help", "auto-review"),
        )
        .await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            metrics
                .render()
                .contains("auto_review_chat_commands_received_total 0\n"),
            "default gateway state must filter comments authored by the hyphenated Forgejo bot login before any compatible mention handling"
        );
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The test webhook payload must serialize before it can be submitted"
    )]
    fn review_requested_pr_payload(requested_reviewer: &str, draft: bool, state: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "review_requested",
            "number": 7,
            "requested_reviewer": {"login": requested_reviewer, "id": 42},
            "pull_request": {
                "number": 7,
                "title": "x",
                "body": "review the current head",
                "draft": draft,
                "state": state,
                "user": {"login": "u", "id": 1},
                "head": {"ref": "t", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            },
            "repository": {
                "name": "r", "full_name": "o/r", "default_branch": "main",
                "owner": {"login": "o", "id": 99}
            },
            "sender": {"login": "alice", "id": 1}
        }))
        .unwrap()
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn send(
        secret: &str,
        event: &str,
        body: Vec<u8>,
        sig: Option<&str>,
        dispatcher: Arc<dyn JobDispatcher>,
    ) -> (StatusCode, String) {
        let app = build_router(AppState::new(secret, dispatcher));
        let mut req = Request::post("/webhooks/forgejo").header(EVENT_HEADER, event);
        if let Some(signature) = sig {
            req = req.header(SIG_HEADER, signature);
        }
        let request = req.body(Body::from(body)).unwrap();
        let resp = app.oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn missing_signature_is_unauthorized() {
        let (status, _) = send(
            "s",
            "pull_request",
            pr_payload("opened", false),
            None,
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bad_signature_is_unauthorized() {
        let body = pr_payload("opened", false);
        let (status, _) = send(
            "s",
            "pull_request",
            body,
            Some("00"),
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn signed_forgejo_pr_webhook_dispatches_without_reading_ci_after_opt_in() {
        use ar_forgejo::Client as ForgejoClient;
        use core::sync::atomic::{AtomicU16, Ordering};
        use tokio::time::{sleep, timeout};
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate};

        let forgejo = MockServer::start().await;
        let number: u64 = 7;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": number, "title": "live title", "state": "open",
                "head": {"ref": "topic", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .mount(&forgejo)
            .await;
        let config_response = Arc::new(AtomicU16::new(200));
        let config = Arc::clone(&config_response);
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/raw/.auto_review.yaml"))
            .and(query_param("ref", "main"))
            .respond_with(move |_: &MockRequest| match config.load(Ordering::SeqCst) {
                200 => ResponseTemplate::new(200)
                    .set_body_string("automatic_review:\n  forgejo_trigger: webhook\n"),
                201 => ResponseTemplate::new(200).set_body_string("{}"),
                422 => ResponseTemplate::new(200)
                    .set_body_string("automatic_review:\n  forgejo_trigger: invalid\n"),
                status => ResponseTemplate::new(status),
            })
            .mount(&forgejo)
            .await;
        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new("s", Arc::<RecordingDispatcher>::clone(&recorder))
                .with_forgejo(Arc::clone(&client))
                .with_ci_review_endpoint("action-token", client),
        );
        let body = pr_payload("opened", false);
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, sign("s", &body))
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        let dispatched = timeout(Duration::from_secs(2), async {
            loop {
                let jobs = recorder.jobs();
                if !jobs.is_empty() {
                    break jobs;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            dispatched.is_ok(),
            "signed PR webhook should start review in webhook mode"
        );
        let jobs = dispatched.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].pr_title, "live title");
        for request in forgejo.received_requests().await.unwrap() {
            assert!(
                matches!(
                    request.url.path(),
                    "/api/v1/repos/o/r/pulls/7" | "/api/v1/repos/o/r/raw/.auto_review.yaml"
                ),
                "unexpected API request: {}",
                request.url
            );
        }

        for status in [503, 404, 422] {
            config_response.store(status, Ordering::SeqCst);
            let response = app
                .clone()
                .oneshot(legacy_ci_request(number))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "status {status}");
            assert_eq!(
                recorder.jobs().len(),
                1,
                "status {status} bypassed webhook opt-in"
            );
        }

        // A freshly readable config selecting default CI can undo the opt-in.
        for (status, expected_jobs) in [(201, 2), (503, 3)] {
            config_response.store(status, Ordering::SeqCst);
            let response = app
                .clone()
                .oneshot(legacy_ci_request(number))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert_eq!(recorder.jobs().len(), expected_jobs);
        }
    }

    #[tokio::test]
    async fn valid_pr_opened_and_synchronized_are_accepted_without_dispatching_review() {
        for action in ["opened", "synchronized"] {
            let body = pr_payload(action, false);
            let sig = sign("s", &body);
            let recorder = RecordingDispatcher::new();
            let (status, _) = send(
                "s",
                "pull_request",
                body,
                Some(&sig),
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "action={action}");
            assert!(recorder.jobs().is_empty(), "action={action}");
        }
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn review_requested_for_configured_bot_is_accepted_without_dispatching_review() {
        let secret = "s";
        let body = review_requested_pr_payload("pr-bot", false, "open");
        let sig = sign(secret, &body);
        let recorder = RecordingDispatcher::new();
        let app = build_router(
            AppState::new(secret, Arc::<RecordingDispatcher>::clone(&recorder))
                .with_bot_identity("pr-bot", "pr-bot"),
        );

        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    async fn review_requested_for_non_bot_is_not_dispatched() {
        let body = review_requested_pr_payload("human-reviewer", false, "open");
        let sig = sign("s", &body);
        let recorder = RecordingDispatcher::new();
        let (status, _) = send(
            "s",
            "pull_request",
            body,
            Some(&sig),
            Arc::<RecordingDispatcher>::clone(&recorder),
        )
        .await;

        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    async fn review_requested_for_draft_or_closed_pr_is_not_dispatched() {
        for (draft, state) in [(true, "open"), (false, "closed")] {
            let body = review_requested_pr_payload("auto_review", draft, state);
            let sig = sign("s", &body);
            let recorder = RecordingDispatcher::new();
            let (status, _) = send(
                "s",
                "pull_request",
                body,
                Some(&sig),
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .await;

            assert_eq!(status, StatusCode::ACCEPTED, "draft={draft} state={state}");
            assert!(
                recorder.jobs().is_empty(),
                "draft={draft} state={state} must not dispatch"
            );
        }
    }

    #[tokio::test]
    async fn draft_pr_is_skipped_and_not_dispatched() {
        let body = pr_payload("opened", true);
        let sig = sign("s", &body);
        let recorder = RecordingDispatcher::new();
        let (status, _) = send(
            "s",
            "pull_request",
            body,
            Some(&sig),
            Arc::<RecordingDispatcher>::clone(&recorder),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    async fn non_actionable_action_is_not_dispatched() {
        let body = pr_payload("closed", false);
        let sig = sign("s", &body);
        let recorder = RecordingDispatcher::new();
        let (status, _) = send(
            "s",
            "pull_request",
            body,
            Some(&sig),
            Arc::<RecordingDispatcher>::clone(&recorder),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::assert_is_empty,
        reason = "Keep the existing nonempty version assertion"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn version_endpoint_returns_name_and_version() {
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::get("/version").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["name"], "auto_review");
        assert!(!json["version"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn healthz_returns_ok() {
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::get("/healthz").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn info_without_wiring_returns_fallback() {
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::get("/info").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["name"], "auto_review");
        assert_eq!(json["info"], "not wired");
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn info_with_full_wiring_returns_runtime_snapshot() {
        use crate::{GatewayInfo, RuntimeIsolationPostureInfo};
        let info = Arc::new(GatewayInfo {
            name: "auto_review",
            version: "0.0.1",
            bot_login: "pr-bot".into(),
            bot_name: "pr-bot".into(),
            learnings: "sqlite".into(),
            history: "sqlite".into(),
            vector: "sqlite".into(),
            dedup: "sqlite".into(),
            llm_tiers: vec!["reasoning", "cheap", "embedding"],
            reasoning_model: "qwen2.5-coder:32b".into(),
            poller_enabled: true,
            readiness_enabled: true,
            providers: vec!["forgejo"],
            runtime_isolation: RuntimeIsolationPostureInfo::oci_default(),
        });
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)).with_info(info));
        let req = Request::get("/info").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["bot_login"], "pr-bot");
        assert!(
            json.get("sandbox").is_none(),
            "normal review runtime no longer exposes a sandbox status: {json}"
        );
        assert_eq!(json["learnings"], "sqlite");
        assert_eq!(json["reasoning_model"], "qwen2.5-coder:32b");
        assert_eq!(json["poller_enabled"], true);
        assert_eq!(json["readiness_enabled"], true);
        let tiers: Vec<String> = json["llm_tiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(tiers, vec!["reasoning", "cheap", "embedding"]);
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn info_reports_runtime_isolation_posture_without_secret_bearing_values() {
        use crate::{GatewayInfo, RuntimeIsolationPostureInfo};

        let secret_bearing_diagnostic =
            "youki failed while opening /run/secrets/ar-token from secret-bearing bundle";
        let info = Arc::new(GatewayInfo {
            name: "auto_review",
            version: "0.0.1",
            bot_login: "pr-bot".into(),
            bot_name: "pr-bot".into(),
            learnings: "sqlite:/var/lib/auto_review/learnings.db".into(),
            history: "sqlite:/var/lib/auto_review/history.db".into(),
            vector: "sqlite:/var/lib/auto_review/vector.db".into(),
            dedup: "sqlite:/var/lib/auto_review/dedup.db".into(),
            llm_tiers: vec!["reasoning", "cheap", "embedding"],
            reasoning_model: "qwen2.5-coder:32b".into(),
            poller_enabled: true,
            readiness_enabled: true,
            providers: vec!["forgejo"],
            runtime_isolation: RuntimeIsolationPostureInfo::oci_setup_failed(
                secret_bearing_diagnostic,
            ),
        });
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)).with_info(info));
        let req = Request::get("/info").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();

        assert_eq!(json["runtime_isolation"]["kind"], "oci_setup_failed");
        assert_eq!(json["runtime_isolation"]["label"], "OCI setup failed");
        assert!(json["runtime_isolation"]["detail"]
            .as_str()
            .unwrap()
            .contains("AR_GATEWAY_BARE"));
        assert!(
            !body.contains("/run/secrets")
                && !body.contains("ar-token")
                && !body.contains("secret-bearing"),
            "GET /info must not leak secret-bearing posture diagnostics: {body}"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn info_surfaces_concrete_sqlite_path_for_persistent_backings() {
        // Operators inspecting /info need to know *which* file the
        // bot opened, not just that "sqlite" was selected — otherwise
        // a deploy that picks the wrong XDG_STATE_HOME (or where the
        // caller meant to override but the env var fell through to
        // the default) is invisible to introspection.
        use crate::{GatewayInfo, RuntimeIsolationPostureInfo};
        let info = Arc::new(GatewayInfo {
            name: "auto_review",
            version: "0.0.1",
            bot_login: "pr-bot".into(),
            bot_name: "pr-bot".into(),
            learnings: "sqlite:/var/lib/auto_review/learnings.db".into(),
            history: "sqlite:/var/lib/auto_review/history.db".into(),
            vector: "sqlite:/var/lib/auto_review/vector.db".into(),
            dedup: "sqlite:/var/lib/auto_review/dedup.db".into(),
            llm_tiers: vec!["reasoning", "cheap", "embedding"],
            reasoning_model: "qwen2.5-coder:32b".into(),
            poller_enabled: true,
            readiness_enabled: true,
            providers: vec!["forgejo"],
            runtime_isolation: RuntimeIsolationPostureInfo::oci_default(),
        });
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)).with_info(info));
        let req = Request::get("/info").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["learnings"],
            "sqlite:/var/lib/auto_review/learnings.db"
        );
        assert_eq!(json["history"], "sqlite:/var/lib/auto_review/history.db");
        assert_eq!(json["vector"], "sqlite:/var/lib/auto_review/vector.db");
        assert_eq!(json["dedup"], "sqlite:/var/lib/auto_review/dedup.db");
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_acknowledges_base_branch_webhook_opt_in_without_dispatch() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER, "title": "feature", "state": "open",
                "head": {"ref": "topic", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .mount(&forgejo)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/raw/.auto_review.yaml"))
            .and(query_param("ref", "main"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("automatic_review:\n  forgejo_trigger: webhook\n"),
            )
            .mount(&forgejo)
            .await;
        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new("s", Arc::<RecordingDispatcher>::clone(&recorder))
                .with_ci_review_endpoint("action-token", client),
        );
        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .body(Body::from(
                r#"{"owner":"o","repo":"r","pr_number":42,"head_sha":"deadbeef"}"#,
            ))
            .unwrap();

        assert_eq!(
            app.oneshot(req).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert!(
            recorder.jobs().is_empty(),
            "webhook mode must suppress the legacy CI dispatch"
        );
    }

    #[tokio::test]
    async fn ci_review_endpoint_fetches_matching_pr_and_dispatches_review_job() {
        ci_review_with_worker_policy(false).await;
    }

    #[tokio::test]
    async fn ci_review_endpoint_discarded_when_repository_switches_before_worker_admission() {
        ci_review_with_worker_policy(true).await;
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    fn legacy_ci_request(pr_number: u64) -> Request<Body> {
        Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .body(Body::from(
                serde_json::json!({
                    "owner": "o", "repo": "r", "pr_number": pr_number,
                    "head_sha": "deadbeef", "force": true
                })
                .to_string(),
            ))
            .unwrap()
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_dispatches_legacy_callbacks_during_config_failures() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER, "title": "feature", "state": "open",
                "head": {"ref": "topic", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .mount(&forgejo)
            .await;
        let recorder = RecordingDispatcher::new();
        let client = Arc::new(Client::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new("s", Arc::<RecordingDispatcher>::clone(&recorder))
                .with_ci_review_endpoint("action-token", client),
        );
        let failures = [
            ResponseTemplate::new(503),
            ResponseTemplate::new(200).set_body_string("broken: ["),
            ResponseTemplate::new(200)
                .set_body_string("automatic_review:\n  forgejo_trigger: invalid\n"),
        ];
        for (index, failure) in failures.into_iter().enumerate() {
            let _policy = Mock::given(method("GET"))
                .and(path("/api/v1/repos/o/r/raw/.auto_review.yaml"))
                .respond_with(failure)
                .expect(2)
                .mount_as_scoped(&forgejo)
                .await;
            let response = app
                .clone()
                .oneshot(legacy_ci_request(PR_NUMBER))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "failure {index}");
            assert_eq!(recorder.jobs().len(), index + 1, "failure {index}");
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_with_worker_policy(switch_to_webhook: bool) {
        use ar_forgejo::Client as ForgejoClient;
        use core::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .and(header("Authorization", "token forgejo-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER,
                "title": "fix: ci-triggered review",
                "body": "review this exact actions head",
                "head": {"ref": "topic", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .expect(2)
            .mount(&forgejo)
            .await;
        let policy_read = AtomicBool::new(false);
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/raw/.auto_review.yaml"))
            .respond_with(move |_: &MockRequest| {
                if policy_read.swap(true, Ordering::SeqCst) && switch_to_webhook {
                    ResponseTemplate::new(200)
                        .set_body_string("automatic_review:\n  forgejo_trigger: webhook\n")
                } else {
                    ResponseTemplate::new(404)
                }
            })
            .expect(2)
            .mount(&forgejo)
            .await;

        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new(
                "webhook-secret",
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .with_ci_review_endpoint("action-token", client),
        );

        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "owner": "o",
                    "repo": "r",
                    "pr_number": PR_NUMBER,
                    "head_sha": "deadbeef",
                    "force": true,
                    "trigger": {"source": "forgejo-actions", "run_id": "123"}
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let jobs = recorder.jobs();
        if switch_to_webhook {
            assert!(jobs.is_empty());
            return;
        }
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].owner, "o");
        assert_eq!(jobs[0].repo, "r");
        assert_eq!(jobs[0].pr_number, 42);
        assert_eq!(jobs[0].head_sha, "deadbeef");
        assert_eq!(jobs[0].pr_title, "fix: ci-triggered review");
        assert_eq!(jobs[0].pr_body, "review this exact actions head");
        assert!(jobs[0].force);
        assert_eq!(jobs[0].base_sha.as_deref(), Some("cafef00d"));
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_defaults_omitted_force_to_false_with_trigger_metadata() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .and(header("Authorization", "token forgejo-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER,
                "title": "fix: ci-triggered review",
                "body": "review this exact actions head",
                "head": {"ref": "topic", "sha": "deadbeef"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .expect(2)
            .mount(&forgejo)
            .await;

        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new(
                "webhook-secret",
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .with_ci_review_endpoint("action-token", client),
        );

        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "owner": "o",
                    "repo": "r",
                    "pr_number": PR_NUMBER,
                    "head_sha": "deadbeef",
                    "trigger": {"source": "forgejo-actions", "run_id": "123"}
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let jobs = recorder.jobs();
        assert_eq!(jobs.len(), 1);
        assert!(!jobs[0].force);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_rejects_stale_head_sha_without_dispatching() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .and(header("Authorization", "token forgejo-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER,
                "title": "fix: ci-triggered review",
                "body": "review only the current PR head",
                "head": {"ref": "topic", "sha": "new-head-sha"},
                "base": {"ref": "main", "sha": "cafef00d"}
            })))
            .expect(1)
            .mount(&forgejo)
            .await;

        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new(
                "webhook-secret",
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .with_ci_review_endpoint("action-token", client),
        );

        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "owner": "o",
                    "repo": "r",
                    "pr_number": PR_NUMBER,
                    "head_sha": "old-head-sha",
                    "force": true,
                    "trigger": {"source": "forgejo-actions", "run_id": "123"}
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_rejects_non_reviewable_pr_after_fetch_without_dispatching() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (draft, state) in [(true, "open"), (false, "closed")] {
            let forgejo = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/v1/repos/o/r/pulls/42"))
                .and(header("Authorization", "token forgejo-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": PR_NUMBER,
                    "title": "fix: ci-triggered review",
                    "body": "review this exact actions head only while reviewable",
                    "draft": draft,
                    "state": state,
                    "head": {"ref": "topic", "sha": "deadbeef"},
                    "base": {"ref": "main", "sha": "cafef00d"}
                })))
                .expect(1)
                .mount(&forgejo)
                .await;

            let recorder = RecordingDispatcher::new();
            let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
            let app = build_router(
                AppState::new(
                    "webhook-secret",
                    Arc::<RecordingDispatcher>::clone(&recorder),
                )
                .with_ci_review_endpoint("action-token", client),
            );

            let req = Request::post("/reviews/ci")
                .header("authorization", "Bearer action-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "owner": "o",
                        "repo": "r",
                        "pr_number": PR_NUMBER,
                        "head_sha": "deadbeef",
                        "force": true,
                        "trigger": {"source": "forgejo-actions", "run_id": "123"}
                    }))
                    .unwrap(),
                ))
                .unwrap();

            let resp = app.oneshot(req).await.unwrap();

            assert_eq!(
                resp.status(),
                StatusCode::CONFLICT,
                "draft={draft} state={state}"
            );
            assert!(recorder.jobs().is_empty(), "draft={draft} state={state}");
        }
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_hides_upstream_forgejo_body_when_pr_fetch_fails() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/o/r/pulls/42"))
            .and(header("Authorization", "token forgejo-token"))
            .respond_with(
                ResponseTemplate::new(500).set_body_string("sensitive forgejo body token=secret"),
            )
            .expect(1)
            .mount(&forgejo)
            .await;

        let recorder = RecordingDispatcher::new();
        let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
        let app = build_router(
            AppState::new(
                "webhook-secret",
                Arc::<RecordingDispatcher>::clone(&recorder),
            )
            .with_ci_review_endpoint("action-token", client),
        );

        let req = Request::post("/reviews/ci")
            .header("authorization", "Bearer action-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "owner": "o",
                    "repo": "r",
                    "pr_number": PR_NUMBER,
                    "head_sha": "deadbeef",
                    "force": true,
                    "trigger": {"source": "forgejo-actions", "run_id": "123"}
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&bytes);

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(!body.contains("sensitive"), "response body was {body:?}");
        assert!(!body.contains("token=secret"), "response body was {body:?}");
        assert!(
            !body.contains("sensitive forgejo body token=secret"),
            "response body was {body:?}"
        );
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_rejects_missing_or_wrong_authorization_before_side_effects() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let expected_token = "expected-action-token";
        let provided_token = "provided-action-token";
        let wrong_authorization = format!("Bearer {provided_token}");
        for authorization in [None, Some(wrong_authorization.as_str())] {
            let forgejo = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/v1/repos/o/r/pulls/42"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": PR_NUMBER,
                    "title": "must not be fetched",
                    "body": "unauthorized requests should stop at the gateway",
                    "head": {"ref": "topic", "sha": "deadbeef"},
                    "base": {"ref": "main", "sha": "cafef00d"}
                })))
                .expect(0)
                .mount(&forgejo)
                .await;

            let recorder = RecordingDispatcher::new();
            let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
            let app = build_router(
                AppState::new(
                    "webhook-secret",
                    Arc::<RecordingDispatcher>::clone(&recorder),
                )
                .with_ci_review_endpoint(expected_token, client),
            );

            let mut builder =
                Request::post("/reviews/ci").header("content-type", "application/json");
            if let Some(value) = authorization {
                builder = builder.header("authorization", value);
            }
            let req = builder
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "owner": "o",
                        "repo": "r",
                        "pr_number": PR_NUMBER,
                        "head_sha": "deadbeef",
                        "force": true,
                        "trigger": {"source": "forgejo-actions", "run_id": "123"}
                    }))
                    .unwrap(),
                ))
                .unwrap();

            let resp = app.oneshot(req).await.unwrap();

            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&bytes);
            assert!(!body.contains(expected_token), "response body was {body:?}");
            assert!(!body.contains(provided_token), "response body was {body:?}");
            assert!(recorder.jobs().is_empty());
        }
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn ci_review_endpoint_rejects_unsafe_owner_or_repo_segments_before_side_effects() {
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (owner, repo) in [
            ("o/r", "r"),
            ("..", "r"),
            ("o?admin=true", "r"),
            ("o#frag", "r"),
            ("o", "r/name"),
            ("o", ".."),
            ("o", "r?admin=true"),
            ("o", "r#frag"),
        ] {
            let forgejo = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path_regex("^/api/v1/repos/.*"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": PR_NUMBER,
                    "title": "must not be fetched",
                    "body": "unsafe owner/repo path segments must stop at the gateway",
                    "head": {"ref": "topic", "sha": "deadbeef"},
                    "base": {"ref": "main", "sha": "cafef00d"}
                })))
                .expect(0)
                .mount(&forgejo)
                .await;

            let recorder = RecordingDispatcher::new();
            let client = Arc::new(ForgejoClient::new(&forgejo.uri(), "forgejo-token").unwrap());
            let app = build_router(
                AppState::new(
                    "webhook-secret",
                    Arc::<RecordingDispatcher>::clone(&recorder),
                )
                .with_ci_review_endpoint("action-token", client),
            );

            let req = Request::post("/reviews/ci")
                .header("authorization", "Bearer action-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "owner": owner,
                        "repo": repo,
                        "pr_number": PR_NUMBER,
                        "head_sha": "deadbeef",
                        "force": true,
                        "trigger": {"source": "forgejo-actions", "run_id": "123"}
                    }))
                    .unwrap(),
                ))
                .unwrap();

            let resp = app.oneshot(req).await.unwrap();

            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "owner={owner:?} repo={repo:?}"
            );
            assert!(recorder.jobs().is_empty(), "owner={owner:?} repo={repo:?}");
        }
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn readyz_without_probe_returns_200() {
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::get("/readyz").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("no probe configured"));
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn readyz_with_healthy_probe_returns_200() {
        use crate::ReadinessProbe;
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/version"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": "9.0.0"})),
            )
            .mount(&server)
            .await;

        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").unwrap());
        let probe = Arc::new(ReadinessProbe::with_ttl(forgejo, Duration::from_secs(60)));
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)).with_readiness(probe));
        let req = Request::get("/readyz").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("9.0.0"), "{text}");
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn readyz_with_failing_probe_returns_503() {
        use crate::ReadinessProbe;
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/version"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").unwrap());
        let probe = Arc::new(ReadinessProbe::with_ttl(forgejo, Duration::from_secs(60)));
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)).with_readiness(probe));
        let req = Request::get("/readyz").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn readiness_cache_serves_repeat_calls_without_re_probing() {
        use crate::ReadinessProbe;
        use ar_forgejo::Client as ForgejoClient;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // `expect(1)` asserts the upstream is hit exactly once even
        // though we call `check()` three times within the TTL.
        Mock::given(method("GET"))
            .and(path("/api/v1/version"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": "9.0.0"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").unwrap());
        let probe = ReadinessProbe::with_ttl(forgejo, Duration::from_secs(60));
        let (h1, _) = probe.check().await;
        let (h2, _) = probe.check().await;
        let (h3, _) = probe.check().await;
        assert!(h1 && h2 && h3);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn metrics_endpoint_emits_prometheus_text_format() {
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(ct.starts_with("text/plain"));
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("# HELP auto_review_webhooks_pull_request_total"));
        assert!(text.contains("# TYPE auto_review_webhooks_pull_request_total counter"));
        assert!(text.contains("auto_review_jobs_dispatched_total 0\n"));
        assert!(text.contains("auto_review_outcome_judge_calls_total 0\n"));
        for result in ["ok", "failed"] {
            assert!(text.contains(&format!(
                "auto_review_outcome_evaluations_total{{result=\"{result}\"}} 0\n"
            )));
        }
        for verb in ["addressed", "incorrect", "wontfix"] {
            assert!(text.contains(&format!(
                "auto_review_finding_feedback_total{{verb=\"{verb}\"}} 0\n"
            )));
        }
        for outcome in [
            "addressed",
            "not_addressed",
            "dismissed_incorrect",
            "dismissed_wont_fix",
            "pending",
            "unknown",
            "closed_unmerged",
        ] {
            for severity in ["error", "warning", "note"] {
                assert!(text.contains(&format!("auto_review_finding_outcomes_total{{outcome=\"{outcome}\",severity=\"{severity}\"}} 0\n")));
            }
        }
        for severity in ["error", "warning", "note"] {
            assert!(text.contains(&format!(
                "auto_review_findings_posted_total{{severity=\"{severity}\"}} 0\n"
            )));
        }
        for category in [
            "correctness",
            "security",
            "reliability",
            "performance",
            "compatibility",
            "ci_coverage",
            "tests",
            "documentation",
            "refactor",
            "naming",
            "style",
        ] {
            assert!(text.contains(&format!(
                "auto_review_findings_posted_by_category_total{{category=\"{category}\"}} 0\n"
            )));
        }
        for (metric, bounds) in [
            ("findings_per_review", "0 1 2 3 5 8 13 21 +Inf"),
            ("cost_usd", "0.01 0.05 0.1 0.25 0.5 1 2 5 +Inf"),
        ] {
            for bound in bounds.split_whitespace() {
                assert!(text.contains(&format!(
                    "auto_review_review_{metric}_bucket{{le=\"{bound}\"}} 0\n"
                )));
            }
            assert!(text.contains(&format!("auto_review_review_{metric}_sum 0\n")));
            assert!(text.contains(&format!("auto_review_review_{metric}_count 0\n")));
        }
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn metrics_track_pr_webhook_intake_without_review_dispatch() {
        let body = pr_payload("opened", false);
        let sig = sign("s", &body);
        let recorder = RecordingDispatcher::new();
        let app = build_router(AppState::new(
            "s",
            Arc::<RecordingDispatcher>::clone(&recorder),
        ));
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("auto_review_webhooks_pull_request_total 1\n"));
        assert!(text.contains("auto_review_jobs_dispatched_total 0\n"));
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn webhook_dedup_replies_ok_without_dispatching_on_retry() {
        use crate::dedup::RecentDeliveries;
        let dedup = Arc::new(RecentDeliveries::new(8));
        let recorder = RecordingDispatcher::new();
        let app = build_router(
            AppState::new("s", Arc::<RecordingDispatcher>::clone(&recorder))
                .with_webhook_dedup(dedup),
        );
        let body = pr_payload("opened", false);
        let sig = sign("s", &body);

        // First delivery: accepted/bookkept without semantic review dispatch.
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, &sig)
            .header(DELIVERY_HEADER, "uuid-1")
            .body(Body::from(body.clone()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());

        // Forgejo retries with the same delivery id: 200 OK,
        // no dispatch.
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, &sig)
            .header(DELIVERY_HEADER, "uuid-1")
            .body(Body::from(body.clone()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            recorder.jobs().len(),
            0,
            "duplicate must NOT trigger semantic review dispatch"
        );

        // The duplicate counter ticks for the rejected request.
        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("auto_review_webhook_duplicates_total 1\n"),
            "{text}"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn webhook_dedup_passes_through_when_no_delivery_header() {
        use crate::dedup::RecentDeliveries;
        // Some old Forgejo / custom posters don't set the
        // delivery header. We must still process the request.
        let dedup = Arc::new(RecentDeliveries::new(8));
        let recorder = RecordingDispatcher::new();
        let app = build_router(
            AppState::new("s", Arc::<RecordingDispatcher>::clone(&recorder))
                .with_webhook_dedup(dedup),
        );
        let body = pr_payload("opened", false);
        let sig = sign("s", &body);
        // No DELIVERY_HEADER.
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(recorder.jobs().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn webhook_throttle_returns_429_when_bucket_empty() {
        use crate::ratelimit::TokenBucket;
        // Burst=2: first two webhooks pass; the third is throttled.
        let bucket = Arc::new(TokenBucket::new(2, 1));
        let app = build_router(
            AppState::new("s", Arc::new(NoOpDispatcher)).with_webhook_rate_limit(bucket),
        );
        let body = pr_payload("opened", false);
        let sig = sign("s", &body);
        let first_request: i32 = 0;
        let initial_request_count: i32 = 2;
        for _ in first_request..initial_request_count {
            let req = Request::post("/webhooks/forgejo")
                .header(EVENT_HEADER, "pull_request")
                .header(SIG_HEADER, &sig)
                .body(Body::from(body.clone()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::ACCEPTED);
        }
        // Third hit: bucket empty.
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // The metric ticks for the rejected request only.
        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("auto_review_webhook_rate_limited_total 1\n"),
            "{text}"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn webhook_throttle_runs_before_hmac_so_unsigned_floods_dont_burn_cpu() {
        use crate::ratelimit::TokenBucket;
        // Burst=1, no signature on the request → throttle still
        // takes the token, then HMAC reject would happen, then
        // throttle on next try.
        let bucket = Arc::new(TokenBucket::new(1, 1));
        let app = build_router(
            AppState::new("s", Arc::new(NoOpDispatcher)).with_webhook_rate_limit(bucket),
        );
        // First unsigned request: throttle passes (token spent),
        // HMAC verify fails → 401.
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .body(Body::from(b"{}".to_vec()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // Second unsigned request: throttle empty → 429
        // (NOT reaching HMAC verify, so we save the CPU).
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .body(Body::from(b"{}".to_vec()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn metrics_track_signature_failures() {
        let body = pr_payload("opened", false);
        let app = build_router(AppState::new("s", Arc::new(NoOpDispatcher)));
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "pull_request")
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("auto_review_webhook_signature_failures_total 1\n"));
        assert!(text.contains("auto_review_jobs_dispatched_total 0\n"));
    }

    #[tokio::test]
    async fn ping_is_pong() {
        let payload = b"{}".to_vec();
        let sig = sign("s", &payload);
        let (status, body) = send("s", "ping", payload, Some(&sig), Arc::new(NoOpDispatcher)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "pong");
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    fn comment_payload(action: &str, body: &str, sender: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": action,
            "comment": {"id": 1, "body": body, "user": {"login": sender, "id": 1}},
            "issue": {
                "number": 7,
                "title": "x",
                "pull_request": {"html_url": "https://forge/o/r/pulls/7"}
            },
            "repository": {
                "name": "r", "full_name": "o/r", "default_branch": "main",
                "owner": {"login": "o", "id": 99}
            },
            "sender": {"login": sender, "id": 1}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn pr_issue_comment_with_mention_is_accepted() {
        let body = comment_payload("created", "@auto_review help", "alice");
        let sig = sign("s", &body);
        let (status, _) = send(
            "s",
            "issue_comment",
            body,
            Some(&sig),
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn issue_comment_with_edited_action_is_ignored() {
        // A user editing their `@bot help` would otherwise refire
        // the chat handler and post a duplicate reply. Forgejo
        // sends a separate webhook for the edit; the bot must
        // act only on Created.
        let secret = "s";
        let app = build_router(AppState::new(secret, Arc::new(NoOpDispatcher)));

        let body = comment_payload("edited", "@auto_review help", "alice");
        let sig = sign(secret, &body);
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "issue_comment")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // No chat command should have been recorded.
        let metrics_req = Request::get("/metrics").body(Body::empty()).unwrap();
        let metrics_resp = app.oneshot(metrics_req).await.unwrap();
        let bytes = to_bytes(metrics_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("auto_review_chat_commands_received_total 0\n"),
            "edited comment must not increment chat counter:\n{text}"
        );
    }

    #[tokio::test]
    async fn issue_comment_from_bot_self_is_ignored() {
        // Sender matches the default bot_login (`auto-review`) —
        // must not act (would loop).
        let body = comment_payload("created", "@auto-review help", "auto-review");
        let sig = sign("s", &body);
        let (status, _) = send(
            "s",
            "issue_comment",
            body,
            Some(&sig),
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    #[expect(
        clippy::shadow_unrelated,
        reason = "Each request or response binding belongs to the HTTP exchange checked immediately below it"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "The webhook request and its in-process routing must succeed before checking the response"
    )]
    async fn issue_comment_self_detection_uses_configured_bot_login() {
        // Operator runs the bot under a different account
        // (`pr-bot`); a comment from that account must be filtered,
        // and a comment from a user named `auto_review_helper` must
        // NOT be filtered (it's not the bot).
        let secret = "s";
        let app = build_router(
            AppState::new(secret, Arc::new(NoOpDispatcher)).with_bot_identity("pr-bot", "pr-bot"),
        );

        // Bot's own comment: ignored (no chat command counter
        // increment).
        let body = comment_payload("created", "@pr-bot help", "pr-bot");
        let sig = sign(secret, &body);
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "issue_comment")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // Non-bot user with "auto_review_helper" name: not the bot
        // any more under the new behaviour.
        let body = comment_payload("created", "@pr-bot help", "auto_review_helper");
        let sig = sign(secret, &body);
        let req = Request::post("/webhooks/forgejo")
            .header(EVENT_HEADER, "issue_comment")
            .header(SIG_HEADER, &sig)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let req = Request::get("/metrics").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        // The bot's own message must not register; the
        // helper's message MUST register, totalling 1.
        assert!(
            text.contains("auto_review_chat_commands_received_total 1\n"),
            "expected exactly one chat command, got:\n{text}"
        );
    }

    #[tokio::test]
    async fn issue_comment_without_mention_is_accepted_silently() {
        let body = comment_payload("created", "thanks for the review", "alice");
        let sig = sign("s", &body);
        let (status, _) = send(
            "s",
            "issue_comment",
            body,
            Some(&sig),
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn unknown_event_is_accepted_silently() {
        let body = b"{}".to_vec();
        let sig = sign("s", &body);
        let (status, _) = send(
            "s",
            // "release" is an event the gateway doesn't currently
            // handle; should ack 202 silently.
            "release",
            body,
            Some(&sig),
            Arc::new(NoOpDispatcher),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
}
