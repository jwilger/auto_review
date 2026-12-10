//! Reconcile an eligible GitHub PR revision against the checks GitHub exposes.

use crate::metrics::Metrics;
use crate::webhook::{is_safe_repo_path_segment, CandidateRejection, ReviewEdits};
use crate::{AppState, GitHubDeps};
use alloc::sync::Arc;
use ar_forge::PullRequestSummary;
use ar_github::{CheckProgress, InstallationRef, ReviewWaitEnd, WebhookRepository, WebhookUser};
use ar_orchestrator::dispatcher::PreparedReview;
use ar_orchestrator::review_history::PrKey;
use ar_orchestrator::ReviewJob;
use ar_review::config::{CheckRequirement, GitHubAutomaticReview};
use ar_review::load_repo_config_from_base;
use core::future::{ready, Future};
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout, Instant};

/// Bound a single readiness query, including pagination.
const API_TIMEOUT: Duration = Duration::from_secs(25);
/// Limit the number of outstanding PR revisions per gateway.
const MAX_CANDIDATES: usize = 512;
/// Maximum interval between retries.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(120);
/// Give CI time to register after the PR event.
const SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(25)
} else {
    Duration::from_secs(30)
};
/// How long one delivery can wait for checks to pass.
const WATCH_WINDOW: Duration = Duration::from_hours(2);

/// In-flight webhook revisions, shared by requests to this gateway.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct Candidates {
    /// Revisions already being checked or waiting for CI.
    active: Mutex<HashMap<Revision, Pending>>,
    /// Bound concurrent comment-to-head lookups.
    lookups: Arc<Semaphore>,
}

/// Follow-ups can upgrade an in-flight lifecycle watch, without bypassing admission.
struct Pending {
    /// Follow-up intent shared with the final worker admission check.
    force: Arc<AtomicBool>,
    /// Installation for a new event that may restore eligibility.
    retry: Option<u64>,
}

impl Default for Candidates {
    fn default() -> Self {
        Self {
            active: Mutex::default(),
            lookups: Arc::new(Semaphore::new(MAX_CANDIDATES)),
        }
    }
}

impl Candidates {
    /// Reserve bounded background capacity before claiming a signed comment.
    pub(crate) fn reserve_comment(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.lookups).try_acquire_owned().ok()
    }
}

#[cfg(test)]
impl Candidates {
    /// Simulate a full lookup pool while exercising the public router.
    pub(crate) fn fill_lookup_pool(&self) -> Option<OwnedSemaphorePermit> {
        let count = u32::try_from(MAX_CANDIDATES).ok()?;
        Arc::clone(&self.lookups).try_acquire_many_owned(count).ok()
    }

    /// Whether all scheduled work has exited.
    pub(crate) async fn is_empty(&self) -> bool {
        self.lookups.available_permits() == MAX_CANDIDATES && self.active.lock().await.is_empty()
    }

    /// Fill or drain the candidate queue independently of the watcher tasks.
    pub(crate) async fn set_candidate_queue_full(&self, full: bool) {
        let mut active = self.active.lock().await;
        if full {
            assert!(active.is_empty());
            active.extend((0..MAX_CANDIDATES).map(|index| {
                (
                    Revision {
                        number: 0,
                        owner: "saturation-fixture".to_owned(),
                        repo: index.to_string(),
                        sha: "deadbeef".to_owned(),
                    },
                    Pending {
                        force: Arc::default(),
                        retry: None,
                    },
                )
            }));
        } else {
            active.clear();
        }
    }
}

/// PR head in a webhook delivery.
#[derive(Deserialize)]
struct Head {
    /// Current commit reported by GitHub.
    sha: String,
}

/// Eligibility fields in a webhook delivery.
#[derive(Deserialize)]
struct PullRequest {
    /// Current source revision.
    head: Head,
}

/// Signed GitHub App pull-request delivery.
#[derive(Deserialize)]
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct PullRequestEvent {
    /// Pull-request lifecycle action.
    action: String,
    /// Changed fields on a PR edit.
    changes: Option<ReviewEdits>,
    /// Installation on the base repository.
    installation: InstallationRef,
    /// Pull-request number in the base repository.
    number: u64,
    /// Pull-request details.
    pull_request: PullRequest,
    /// Base repository, even for a fork PR.
    repository: WebhookRepository,
    /// Actor responsible for the edit (not needed for existing lifecycle events).
    sender: Option<WebhookUser>,
}

impl PullRequestEvent {
    /// Edits defer delivery dedup until the candidate can be admitted.
    pub(crate) fn is_edit(&self) -> bool {
        self.action == "edited"
    }
}

/// Identity of one candidate review.
#[derive(Clone, Eq, Hash, PartialEq)]
struct Revision {
    /// Pull-request number in the repository.
    number: u64,
    /// Base repository owner.
    owner: String,
    /// Base repository name.
    repo: String,
    /// Source commit to review.
    sha: String,
}

/// Result of checking readiness after a worker slot opens.
enum Admission {
    /// The current job was handed to the worker.
    Dispatched,
    /// The worker slot did not open in time.
    Expired,
    /// The PR moved on.
    Obsolete,
    /// The watch should continue.
    Retry,
}

/// Base branch and its repository-controlled admission policy for this watch.
#[derive(Clone, Eq, PartialEq)]
struct Policy {
    /// Discard the watch if the PR is retargeted.
    base: String,
    /// Policy read from the trusted branch, not the proposed changes.
    config: GitHubAutomaticReview,
}

impl Policy {
    /// Verify the PR is still eligible under the loaded policy.
    fn permits(&self, pr: &PullRequestSummary, revision: &Revision) -> bool {
        pr.state == "open"
            && pr.head.sha == revision.sha
            && pr.base.ref_name == self.base
            && (!pr.draft || self.config.allow_drafts)
    }
}

/// What the current PR and its checks allow.
enum Readiness {
    /// The revision no longer satisfies the live PR eligibility rules.
    Obsolete,
    /// Checks permit dispatch.
    Ready(PreparedReview),
    /// Try again after backing off.
    Waiting,
}

/// Recheck a queued job immediately after it acquires a worker slot.
async fn admit(
    github: &GitHubDeps,
    revision: &Revision,
    policy: &Policy,
    started: Instant,
    follow_up: &Arc<AtomicBool>,
) -> Admission {
    let (notify, result) = oneshot::channel();
    let gateway = github.clone();
    let candidate = revision.clone();
    let admission_policy = policy.clone();
    let pending_force = Arc::clone(follow_up);
    let key = PrKey {
        owner: revision.owner.clone(),
        pr_number: revision.number,
        repo: revision.repo.clone(),
    };
    github
        .dispatcher
        .dispatch_when_ready(
            key,
            Box::pin(async move {
                let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
                if remaining.is_zero() || notify.is_closed() {
                    return None;
                }
                // Consume follow-ups before the final metadata read. Later edits may
                // not be in that snapshot; the watch will schedule another pass.
                let force = pending_force.swap(false, Ordering::Relaxed);
                let checked = timeout(API_TIMEOUT.min(remaining), async {
                    if load_policy(&gateway, &candidate).await?.as_ref() != Some(&admission_policy)
                    {
                        return Ok(Readiness::Obsolete);
                    }
                    reconcile(&gateway, &candidate, &admission_policy)
                        .await
                        .map_err(|error| {
                            tracing::debug!(%error, "Could not confirm GitHub review admission");
                        })
                })
                .await;
                let (admission, job) = match checked {
                    Ok(Ok(Readiness::Ready(mut review))) => {
                        review.job.force = force;
                        (Admission::Dispatched, Some(review))
                    }
                    Ok(Ok(Readiness::Obsolete)) => (Admission::Obsolete, None),
                    _ => (Admission::Retry, None),
                };
                if force && job.is_none() {
                    pending_force.store(true, Ordering::Relaxed);
                }
                if notify.send(admission).is_ok() {
                    job
                } else {
                    None
                }
            }),
        )
        .await;
    let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
    match timeout(remaining, result).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) if !remaining.is_zero() => Admission::Retry,
        _ => Admission::Expired,
    }
}

/// Inspect live PR metadata and checks before creating a job.
async fn reconcile(
    github: &GitHubDeps,
    revision: &Revision,
    policy: &Policy,
) -> Result<Readiness, ar_github::Error> {
    if policy.config.required_checks.is_empty() {
        let pr = fetch_pr(github, revision).await?;
        return Ok(readiness_from_pr(revision, policy, pr));
    }
    let client = github.host.client();
    let owner = &revision.owner;
    let repo = &revision.repo;
    let number = revision.number;
    let token = github.host.readiness_token_for(owner, repo).await?;
    let (pr, merge_sha) = client
        .get_pull_request_and_merge_sha(owner, repo, number, &token)
        .await?;
    if !policy.permits(&pr, revision) {
        return Ok(Readiness::Obsolete);
    }
    let head = revision.sha.as_str();
    let refs = [Some(head), merge_sha.as_deref().filter(|sha| *sha != head)];
    let mut observed = HashSet::new();
    for sha in refs.into_iter().flatten() {
        if !valid_sha(sha) {
            return Ok(Readiness::Waiting);
        }
        let signals = client.check_progress(owner, repo, sha, &token).await?;
        if !requirements_met(&policy.config, &signals, &mut observed) {
            return Ok(Readiness::Waiting);
        }
    }
    if observed.len() != policy.config.required_checks.len() {
        return Ok(Readiness::Waiting);
    }
    // Checks took network round trips: make sure the reviewed revision and
    // merge ref are still current before spending model budget.
    let (current_pr, current_merge_sha) = client
        .get_pull_request_and_merge_sha(owner, repo, number, &token)
        .await?;
    if !policy.permits(&current_pr, revision) {
        return Ok(Readiness::Obsolete);
    }
    if merge_sha != current_merge_sha || pr.base.sha != current_pr.base.sha {
        return Ok(Readiness::Waiting);
    }
    Ok(readiness_from_pr(revision, policy, current_pr))
}

/// Match only configured names, requiring all matching signals to satisfy the policy.
fn requirements_met(
    policy: &GitHubAutomaticReview,
    signals: &[(String, CheckProgress)],
    observed: &mut HashSet<String>,
) -> bool {
    signals.iter().all(|signal| {
        let name = &signal.0;
        let Some(requirement) = policy.required_checks.get(name) else {
            return true;
        };
        observed.insert(name.clone());
        matches!(
            (*requirement, signal.1),
            (_, CheckProgress::Passed) | (CheckRequirement::Complete, CheckProgress::Complete)
        )
    })
}

/// Construct the job only for the eligible current revision.
fn readiness_from_pr(revision: &Revision, policy: &Policy, pr: PullRequestSummary) -> Readiness {
    if !policy.permits(&pr, revision) {
        return Readiness::Obsolete;
    }
    let job = ReviewJob {
        owner: revision.owner.clone(),
        repo: revision.repo.clone(),
        pr_number: revision.number,
        head_sha: revision.sha.clone(),
        pr_title: pr.title.clone(),
        pr_body: pr.body.clone(),
        base_sha: Some(pr.base.sha.clone()),
        force: false,
    };
    Readiness::Ready(PreparedReview::new(job, pr))
}

/// Start one background watch for an eligible PR revision.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) async fn schedule(
    state: &AppState,
    github: GitHubDeps,
    evt: PullRequestEvent,
    duplicate: impl Future<Output = bool>,
) -> Result<(), CandidateRejection> {
    let (force, retry) = match evt.action.as_str() {
        "opened" | "synchronize" => (false, false),
        "ready_for_review" | "reopened" => (false, true),
        "edited"
            if evt.changes.is_some_and(|changes| changes.affects_review())
                && evt.sender.is_some_and(|sender| {
                    !sender.is_bot() && !sender.login.eq_ignore_ascii_case(&github.bot_login)
                }) =>
        {
            (true, true)
        }
        _ => return CandidateRejection::check_duplicate(duplicate).await,
    };
    let revision = Revision {
        owner: evt.repository.owner.login,
        repo: evt.repository.name,
        number: evt.number,
        sha: evt.pull_request.head.sha,
    };
    enqueue(
        Arc::clone(&state.metrics),
        github,
        revision,
        evt.installation.id,
        (force, retry),
        Instant::now(),
        duplicate,
    )
    .await
}

/// Resolve the current PR head off the HTTP path; comments do not name a review revision.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) fn schedule_comment(
    state: &AppState,
    github: GitHubDeps,
    repository: &WebhookRepository,
    number: u64,
    installation: InstallationRef,
    permit: OwnedSemaphorePermit,
) {
    if !is_safe_repo_path_segment(&repository.owner.login)
        || !is_safe_repo_path_segment(&repository.name)
    {
        return;
    }
    let metrics = Arc::clone(&state.metrics);
    let mut revision = Revision {
        owner: repository.owner.login.clone(),
        repo: repository.name.clone(),
        number,
        sha: String::new(),
    };
    tokio::spawn(async move {
        let _permit = permit;
        let started = Instant::now();
        let mut delay = SETTLE;
        github
            .host
            .remember_installation(&revision.owner, &revision.repo, installation.id)
            .await;
        loop {
            let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                tracing::warn!(pr = number, "GitHub comment admission expired");
                break;
            }
            match timeout(API_TIMEOUT.min(remaining), fetch_pr(&github, &revision)).await {
                Ok(Ok(pr)) if pr.state == "open" => {
                    revision.sha = pr.head.sha;
                    if enqueue(
                        Arc::clone(&metrics),
                        github.clone(),
                        revision.clone(),
                        installation.id,
                        (true, true),
                        started,
                        ready(false),
                    )
                    .await
                    .is_ok()
                    {
                        break;
                    }
                }
                Ok(Ok(_)) => break,
                Ok(Err(error)) if !retryable_comment_lookup(&error) => {
                    tracing::debug!(%error, pr = number, "GitHub comment lookup rejected");
                    break;
                }
                _ => {}
            }
            sleep(delay.min(WATCH_WINDOW.saturating_sub(started.elapsed()))).await;
            delay = delay.saturating_mul(2).min(MAX_RETRY_DELAY);
        }
    });
}

/// GitHub can also report exhausted rate limits as a forbidden response.
#[expect(
    clippy::rest_pattern_accessible_field,
    reason = "Only HTTP status determines whether to retry"
)]
fn retryable_comment_lookup(error: &ar_github::Error) -> bool {
    matches!(
        error,
        ar_github::Error::Http(_)
            | ar_github::Error::Timeout(_)
            | ar_github::Error::Api {
                status: 403 | 408 | 429 | 500..=599,
                ..
            }
    )
}

/// Coalesce events naming the same revision until they can use a worker slot.
async fn enqueue(
    metrics: Arc<Metrics>,
    github: GitHubDeps,
    revision: Revision,
    installation: u64,
    intent: (bool, bool),
    first_attempt: Instant,
    duplicate: impl Future<Output = bool>,
) -> Result<(), CandidateRejection> {
    let (force, retry) = intent;
    if !is_safe_repo_path_segment(&revision.owner)
        || !is_safe_repo_path_segment(&revision.repo)
        || !valid_sha(&revision.sha)
    {
        return CandidateRejection::check_duplicate(duplicate).await;
    }
    let pending_force = {
        let mut active = github.review_candidates.active.lock().await;
        if active.len() >= MAX_CANDIDATES && !active.contains_key(&revision) {
            return Err(CandidateRejection::Full);
        }
        // Keep the slot (or coalescing target) available until the delivery is claimed.
        CandidateRejection::check_duplicate(duplicate).await?;
        if let Some(pending) = active.get_mut(&revision) {
            if force {
                pending.force.store(true, Ordering::Relaxed);
            }
            if retry {
                pending.retry = Some(installation);
            }
            return Ok(());
        }
        let pending_force = Arc::new(AtomicBool::new(force));
        let _prior = active.insert(
            revision.clone(),
            Pending {
                force: Arc::clone(&pending_force),
                retry: None,
            },
        );
        pending_force
    };
    tokio::spawn(async move {
        let mut current_installation = installation;
        let mut started = first_attempt;
        loop {
            let dispatched = watch(
                &github,
                &metrics,
                &revision,
                current_installation,
                &pending_force,
                started,
            )
            .await;
            let mut active = github.review_candidates.active.lock().await;
            let queued_installation = active
                .get_mut(&revision)
                .and_then(|pending| pending.retry.take());
            if let Some(next_installation) =
                queued_installation.filter(|_| !dispatched || pending_force.load(Ordering::Relaxed))
            {
                current_installation = next_installation;
                started = Instant::now();
            } else {
                active.remove(&revision);
                break;
            }
        }
    });
    Ok(())
}

/// Reject non-hex values before interpolating a SHA into an API path.
fn valid_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Fetch PR metadata without requesting check permissions.
async fn fetch_pr(
    github: &GitHubDeps,
    revision: &Revision,
) -> Result<PullRequestSummary, ar_github::Error> {
    let owner = &revision.owner;
    let repo = &revision.repo;
    let token = github.host.installation_token_for(owner, repo).await?;
    github
        .host
        .client()
        .get_pull_request(owner, repo, revision.number, &token)
        .await
}

/// Read the policy once per watch from the live PR's trusted base branch.
async fn load_policy(github: &GitHubDeps, revision: &Revision) -> Result<Option<Policy>, ()> {
    let pr = fetch_pr(github, revision).await.map_err(|error| {
        tracing::debug!(%error, "Could not read GitHub PR metadata for admission");
    })?;
    if pr.state != "open" || pr.head.sha != revision.sha {
        return Ok(None);
    }
    let base = pr.base.ref_name.clone();
    let loaded =
        load_repo_config_from_base(github.host.as_ref(), &revision.owner, &revision.repo, &base)
            .await;
    if loaded.warning.is_some() {
        return Err(());
    }
    let config = match loaded.config.github_automatic_review() {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(owner = %revision.owner, repo = %revision.repo, pr = revision.number, %error,
                "Skipping automatic review because the base-branch admission policy is invalid");
            return Ok(None);
        }
    };
    let policy = Policy { base, config };
    Ok(policy.permits(&pr, revision).then_some(policy))
}

/// Retry unavailable metadata and config without ever falling back to ungated dispatch.
async fn wait_for_policy(
    github: &GitHubDeps,
    revision: &Revision,
    started: Instant,
) -> Option<Policy> {
    let mut delay = SETTLE;
    loop {
        let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return None;
        }
        if let Ok(Ok(policy)) =
            timeout(API_TIMEOUT.min(remaining), load_policy(github, revision)).await
        {
            return policy;
        }
        tracing::debug!(owner = %revision.owner, repo = %revision.repo, pr = revision.number,
            "GitHub admission policy could not be read; will retry");
        sleep(delay.min(WATCH_WINDOW.saturating_sub(started.elapsed()))).await;
        delay = delay.saturating_mul(2).min(MAX_RETRY_DELAY);
    }
}

/// Retry only within the watch window, stopping if the PR moves on.
async fn watch(
    github: &GitHubDeps,
    metrics: &Metrics,
    revision: &Revision,
    installation: u64,
    pending_force: &Arc<AtomicBool>,
    started: Instant,
) -> bool {
    github
        .host
        .remember_installation(&revision.owner, &revision.repo, installation)
        .await;
    let Some(policy) = wait_for_policy(github, revision, started).await else {
        return false;
    };
    let pending_id = if policy.config.required_checks.is_empty() {
        None
    } else {
        let write = github.host.update_review_wait_status(
            &revision.owner,
            &revision.repo,
            &revision.sha,
            &github.bot_login,
            None,
        );
        if let Ok(id) = write.await {
            id
        } else {
            tracing::warn!(owner = %revision.owner, repo = %revision.repo, pr = revision.number,
                "Could not publish the GitHub wait status");
            None
        }
    };
    if let Some(reason) =
        wait_and_dispatch(github, metrics, revision, &policy, started, pending_force).await
    {
        report_wait_end(github, revision, pending_id, reason).await;
        return false;
    }
    true
}

/// Reconcile and dispatch, returning why the watch stopped if it did not dispatch.
async fn wait_and_dispatch(
    github: &GitHubDeps,
    metrics: &Metrics,
    revision: &Revision,
    policy: &Policy,
    started: Instant,
    pending_force: &Arc<AtomicBool>,
) -> Option<ReviewWaitEnd> {
    let mut delay = if policy.config.required_checks.is_empty() {
        Duration::ZERO
    } else {
        SETTLE.saturating_sub(started.elapsed())
    };
    loop {
        sleep(delay.min(WATCH_WINDOW.saturating_sub(started.elapsed()))).await;
        let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Some(ReviewWaitEnd::TimedOut);
        }
        match timeout(
            API_TIMEOUT.min(remaining),
            reconcile(github, revision, policy),
        )
        .await
        {
            Ok(Ok(Readiness::Obsolete)) => return Some(ReviewWaitEnd::Canceled),
            Ok(Ok(Readiness::Ready(_))) => {
                match admit(github, revision, policy, started, pending_force).await {
                    Admission::Dispatched => {
                        metrics.record_job_dispatched();
                        return None;
                    }
                    Admission::Obsolete => return Some(ReviewWaitEnd::Canceled),
                    Admission::Expired => return Some(ReviewWaitEnd::TimedOut),
                    Admission::Retry => (),
                }
            }
            Ok(Ok(Readiness::Waiting)) => (),
            Ok(Err(_)) | Err(_) => tracing::debug!(
                owner = %revision.owner, repo = %revision.repo, pr = revision.number,
                "GitHub review readiness could not be read; will retry"
            ),
        }
        delay = delay.max(SETTLE).saturating_mul(2).min(MAX_RETRY_DELAY);
    }
}

/// Retire the watch's own pending status without overwriting a newer review.
async fn report_wait_end(
    github: &GitHubDeps,
    revision: &Revision,
    pending_id: Option<u64>,
    reason: ReviewWaitEnd,
) {
    if let Some(id) = pending_id {
        let write = github.host.update_review_wait_status(
            &revision.owner,
            &revision.repo,
            &revision.sha,
            &github.bot_login,
            Some((id, reason)),
        );
        if write.await.is_err() {
            tracing::warn!(owner = %revision.owner, repo = %revision.repo, pr = revision.number,
                "Could not publish the terminal GitHub watch status");
        }
    }
    tracing::info!(owner = %revision.owner, repo = %revision.repo, pr = revision.number,
        sha = %revision.sha, ?reason, "GitHub review watch ended without dispatch");
}
