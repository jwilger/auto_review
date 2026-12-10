//! Admission from signed Forgejo PR lifecycle deliveries.

use crate::webhook::{is_safe_repo_path_segment, CandidateRejection};
use crate::{AppState, ForgejoDeps};
use alloc::sync::Arc;
use ar_forge::PullRequestSummary;
use ar_forgejo::{ActionJobProgress, Client, PullRequestEvent, ReviewWaitEnd};
use ar_orchestrator::dispatcher::{PreparedReview, ReviewPreparation};
use ar_orchestrator::review_history::PrKey;
use ar_orchestrator::ReviewJob;
use ar_review::config::{AutomaticReview, CheckRequirement, ForgejoTrigger};
use ar_review::load_repo_config_from_base;
use ar_review::trusted_files::{ConfigProvenance, REPO_CONFIG_FILE_NAMES};
use core::future::{ready, Future};
use core::sync::atomic::{AtomicBool, Ordering};
use core::{mem, time::Duration};
use std::collections::{HashMap, HashSet};
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout, Instant};

/// Bounds a sequence of admission API reads.
const API_TIMEOUT: Duration = Duration::from_secs(25);
/// Maximum number of concurrent distinct revision watches.
const MAX_CANDIDATES: usize = 512;
/// Largest delay between polls.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(120);
/// Maximum number of branch opt-ins remembered by a gateway.
const MAX_TRIGGER_OPT_INS: usize = 4096;
/// Grace period for Actions to register jobs.
const SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(25)
} else {
    Duration::from_secs(30)
};
/// Lifetime of an individual admission watch.
const WATCH_WINDOW: Duration = Duration::from_hours(2);

/// Coalesce concurrent candidate deliveries, retaining a possible readiness transition.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct Candidates {
    /// Revisions already being checked or waiting for CI.
    active: Mutex<HashMap<Revision, Pending>>,
    /// Bound concurrent comment-to-head lookups.
    lookups: Arc<Semaphore>,
    /// Bound inventory reads separately from ordinary comment lookups.
    submission_scans: Arc<Semaphore>,
    /// PRs whose durable submission wakeups are currently being processed.
    submissions: Mutex<HashSet<PrKey>>,
}

/// Follow-ups can upgrade an in-flight lifecycle watch, without bypassing admission.
struct Pending {
    /// Follow-up intent shared with the final worker admission check.
    force: Arc<AtomicBool>,
    /// Another event may have restored eligibility.
    retry: bool,
}

impl Default for Candidates {
    fn default() -> Self {
        Self {
            active: Mutex::default(),
            lookups: Arc::new(Semaphore::new(MAX_CANDIDATES)),
            submission_scans: Arc::new(Semaphore::new(MAX_CANDIDATES)),
            submissions: Mutex::default(),
        }
    }
}

/// Why a signed event should enter the automatic watcher.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) enum Trigger {
    /// New discussion or edited PR context on an existing head.
    FollowUp,
    /// Opening or pushing to a PR.
    Push,
    /// Hand back the admission outcome for a durable wakeup.
    Submission(oneshot::Sender<WatchOutcome>),
    /// Reopening or marking a PR ready.
    Transition,
}

impl Candidates {
    /// Reserve bounded background capacity before claiming a signed comment.
    pub(crate) fn reserve_comment(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.lookups).try_acquire_owned().ok()
    }

    /// Bound concurrent scans without charging the ordinary comment queue.
    pub(crate) fn reserve_submission_scan(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.submission_scans).try_acquire_owned().ok()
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
        self.lookups.available_permits() == MAX_CANDIDATES
            && self.active.lock().await.is_empty()
            && self.submissions.lock().await.is_empty()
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
                        retry: false,
                    },
                )
            }));
        } else {
            active.clear();
        }
    }
}

/// Shared by callback intake, callback worker admission, and webhook watches.
#[derive(Default)]
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct TriggerHistory(Mutex<TriggerOptIns>);

/// Base repository and exact target branch, independent of PR or revision.
#[derive(Eq, Hash, PartialEq)]
struct Target {
    /// Live base branch name.
    base: String,
    /// Case-folded repository owner.
    owner: String,
    /// Case-folded repository name.
    repo: String,
}

/// A positive webhook observation, including which file must be superseded.
struct OptIn {
    /// When the most recent positive read was recorded.
    observed: Instant,
    /// Whether the higher-priority `.yaml` file reported webhook mode.
    primary: bool,
}

/// Bounded store of positive webhook observations.
#[derive(Default)]
struct TriggerOptIns {
    /// Remembered branch opt-ins.
    branches: HashMap<Target, OptIn>,
    /// Whether the capacity warning has already been logged.
    warned_at_capacity: bool,
}

/// A fresh observation, distinct from a loader fallback.
enum PolicyRead {
    /// Config was parsed but the automatic policy did not validate.
    Invalid,
    /// A usable policy, including defaults when no file was found.
    Readable(AutomaticReview),
    /// The loader could not fetch or parse trusted config.
    Unreadable,
}

/// Fresh policy for the watcher and the resulting callback veto.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) struct TriggerRead {
    /// Only a fresh policy can enable a webhook review.
    policy: PolicyRead,
    /// A callback must defer to either a fresh or remembered webhook opt-in.
    veto_callback: bool,
}

impl TriggerRead {
    /// Whether a callback must be suppressed.
    pub(crate) const fn veto_callback(&self) -> bool {
        self.veto_callback
    }
}

impl TriggerHistory {
    /// Resolve trusted policy and update the callback veto as one observation.
    pub(crate) async fn load(
        &self,
        host: &Client,
        owner: &str,
        repo: &str,
        base: &str,
    ) -> TriggerRead {
        let started = Instant::now();
        let loaded = load_repo_config_from_base(host, owner, repo, base).await;
        let webhook_requested =
            loaded.warning.is_none() && loaded.config.forgejo_webhook_requested();
        let policy = if loaded.warning.is_some() {
            PolicyRead::Unreadable
        } else {
            match loaded.config.automatic_review() {
                Ok(config) => PolicyRead::Readable(config),
                Err(_) => PolicyRead::Invalid,
            }
        };
        #[expect(
            clippy::rest_pattern_accessible_field,
            reason = "The loader already knows the base ref; only file precedence matters here"
        )]
        let file = match loaded.provenance {
            ConfigProvenance::BaseBranch { path, .. } => Some(path == REPO_CONFIG_FILE_NAMES[0]),
            ConfigProvenance::Default => None,
        };
        let target = Target {
            base: base.to_owned(),
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
        };
        let veto_callback =
            self.0
                .lock()
                .await
                .observe(target, started, &policy, file, webhook_requested);
        TriggerRead {
            policy,
            veto_callback,
        }
    }
}

impl TriggerOptIns {
    /// Retain positive evidence across failures, including ambiguous raw-file 404s.
    fn observe(
        &mut self,
        target: Target,
        started: Instant,
        policy: &PolicyRead,
        file: Option<bool>,
        webhook_requested: bool,
    ) -> bool {
        let known = self.branches.get_mut(&target);
        // A bad check requirement cannot undo an explicit trusted cutover.
        if webhook_requested {
            let primary = file == Some(true);
            let observed = Instant::now();
            if let Some(opt_in) = known {
                opt_in.observed = observed;
                opt_in.primary |= primary;
            } else if self.branches.len() < MAX_TRIGGER_OPT_INS {
                let _prior = self.branches.insert(target, OptIn { observed, primary });
            } else if !mem::replace(&mut self.warned_at_capacity, true) {
                tracing::warn!(
                    "Forgejo trigger history full; additional opt-ins will not be remembered during config outages"
                );
            } else {
                // The current readable opt-in still suppresses this callback.
            }
            return true;
        }
        if let (&PolicyRead::Readable(_), Some(primary)) = (policy, file) {
            // A missing higher-priority file could be an outage, not a deletion.
            // Don't let an overlapping CI read erase a newly recorded opt-in either.
            if let Some(opt_in) = known {
                if started <= opt_in.observed || (opt_in.primary && !primary) {
                    return true;
                }
                self.branches.remove(&target);
            }
            return false;
        }
        known.is_some()
    }
}

/// Base repository, PR, and revision named by a signed event.
#[derive(Clone, Eq, Hash, PartialEq)]
struct Revision {
    /// Repository-local PR number.
    number: u64,
    /// Base repository owner.
    owner: String,
    /// Base repository name.
    repo: String,
    /// Candidate head commit.
    sha: String,
}

/// Admission policy pinned to the live base branch at watch start.
#[derive(Clone, PartialEq, Eq)]
struct Policy {
    /// Base ref used to read trusted config.
    base: String,
    /// Resolved policy.
    config: AutomaticReview,
}

impl Policy {
    /// Verify that the revision and its base still qualify.
    fn permits(&self, pr: &PullRequestSummary, revision: &Revision) -> bool {
        is_current(pr, revision)
            && pr.base.ref_name == self.base
            && (!pr.draft || self.config.allow_drafts)
    }
}

/// Result of the admission watch, distinct from review execution.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) enum WatchOutcome {
    /// A review was admitted; durable wakeups also carry its completion receipt.
    Admitted(Option<oneshot::Receiver<()>>),
    /// The watch expired or no longer applies; no review will run.
    Terminal,
}

/// Outcome of reconciling a watch with the forge.
enum Readiness {
    /// The candidate or policy no longer applies.
    Obsolete,
    /// A job constructed from live metadata.
    Ready(PreparedReview),
    /// Allow another attempt within the watch window.
    Waiting,
}

/// Schedule only after webhook authentication. Host calls happen off the intake path.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) async fn schedule(
    state: &AppState,
    deps: ForgejoDeps,
    evt: PullRequestEvent,
    trigger: Trigger,
    duplicate: impl Future<Output = bool>,
) -> Result<(), CandidateRejection> {
    let revision = Revision {
        number: evt.number,
        owner: evt.repository.owner.login,
        repo: evt.repository.name,
        sha: evt.pull_request.head.sha,
    };
    enqueue(state, deps, revision, trigger, Instant::now(), duplicate).await
}

/// Resolve the current PR head off the HTTP path; old comment payloads lack it.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) fn schedule_comment(
    state: &AppState,
    deps: ForgejoDeps,
    owner: String,
    repo: String,
    number: u64,
    permit: OwnedSemaphorePermit,
) {
    if !is_safe_repo_path_segment(&owner) || !is_safe_repo_path_segment(&repo) {
        return;
    }
    let lookup_state = state.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let started = Instant::now();
        let mut delay = SETTLE;
        let mut revision = Revision {
            owner,
            repo,
            number,
            sha: String::new(),
        };
        loop {
            let remaining = WATCH_WINDOW.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                tracing::warn!(pr = number, "Forgejo comment admission expired");
                break;
            }
            let lookup = deps
                .host
                .get_pull_request(&revision.owner, &revision.repo, number);
            match timeout(API_TIMEOUT.min(remaining), lookup).await {
                Ok(Ok(pr)) if pr.state.eq_ignore_ascii_case("open") => {
                    revision.sha = pr.head.sha;
                    if enqueue(
                        &lookup_state,
                        deps.clone(),
                        revision.clone(),
                        Trigger::FollowUp,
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
                    tracing::debug!(%error, pr = number, "Forgejo comment lookup rejected");
                    break;
                }
                _ => {}
            }
            sleep(delay.min(WATCH_WINDOW.saturating_sub(started.elapsed()))).await;
            delay = backoff(delay);
        }
    });
}

/// Recover persisted wakeups on startup and retry when in-process queues were full.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) async fn recover_submissions(state: &AppState, after: i64) -> i64 {
    let Some(deps) = state.forgejo.as_ref() else {
        return 0;
    };
    let Some(store) = deps.submissions.get() else {
        return 0;
    };
    match store.pending(after, MAX_CANDIDATES).await {
        Ok(keys) => {
            let next = if keys.len() == MAX_CANDIDATES {
                keys.last().map_or(0, |entry| entry.0)
            } else {
                0
            };
            for (_, key) in keys {
                start_submission(state, deps, key).await;
            }
            next
        }
        Err(error) => {
            tracing::warn!(%error, "could not recover Forgejo submission wakeups");
            after
        }
    }
}

/// Start at most one in-process drain for a PR. Failure to start leaves it pending.
#[expect(
    clippy::pub_with_shorthand,
    reason = "Keep rustfmt's canonical spelling for crate-only visibility"
)]
pub(crate) async fn start_submission(state: &AppState, deps: &ForgejoDeps, key: PrKey) {
    {
        let mut submissions = deps.review_candidates.submissions.lock().await;
        if submissions.len() >= MAX_CANDIDATES || !submissions.insert(key.clone()) {
            return;
        }
    }
    let app = state.clone();
    let forgejo = deps.clone();
    tokio::spawn(async move {
        let drain = async {
            let store = forgejo
                .submissions
                .get()
                .ok_or_else(|| anyhow::anyhow!("Forgejo submission storage is not initialized"))?;
            while let Some(generation) = store.generation(&key).await? {
                if !run_submission(&app, &forgejo, &key).await {
                    break;
                }
                store.complete(&key, generation).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        if let Err(error) = drain.await {
            tracing::warn!(%error, pr = key.pr_number, "could not drain Forgejo submission wakeup");
        }
        forgejo
            .review_candidates
            .submissions
            .lock()
            .await
            .remove(&key);
    });
}

/// Resolve the live revision and wait for a terminal review outcome.
#[expect(
    clippy::rest_pattern_accessible_field,
    reason = "only the HTTP status determines retryability"
)]
async fn run_submission(state: &AppState, deps: &ForgejoDeps, key: &PrKey) -> bool {
    let lookup = deps
        .host
        .get_pull_request(&key.owner, &key.repo, key.pr_number);
    let pr = match timeout(API_TIMEOUT, lookup).await {
        Ok(Ok(pr)) if pr.state.eq_ignore_ascii_case("open") => pr,
        Ok(Ok(_)) => return true,
        Ok(Err(error)) => {
            tracing::debug!(%error, pr = key.pr_number, "Forgejo submission lookup unavailable");
            return matches!(
                error,
                ar_forgejo::Error::Api {
                    status: 404 | 410,
                    ..
                }
            );
        }
        Err(_) => return false,
    };
    let revision = Revision {
        number: key.pr_number,
        owner: key.owner.clone(),
        repo: key.repo.clone(),
        sha: pr.head.sha,
    };
    let (admitted, receipt) = oneshot::channel();
    if enqueue(
        state,
        deps.clone(),
        revision,
        Trigger::Submission(admitted),
        Instant::now(),
        ready(false),
    )
    .await
    .is_err()
    {
        return false;
    }
    match receipt.await {
        Ok(WatchOutcome::Terminal) => true,
        Ok(WatchOutcome::Admitted(Some(completion))) => completion.await.is_ok(),
        Ok(WatchOutcome::Admitted(None)) | Err(_) => false,
    }
}

/// Retry transport failures, throttling and server errors, not missing PRs.
#[expect(
    clippy::rest_pattern_accessible_field,
    reason = "Only HTTP status determines whether to retry"
)]
fn retryable_comment_lookup(error: &ar_forgejo::Error) -> bool {
    matches!(
        error,
        ar_forgejo::Error::Http(_)
            | ar_forgejo::Error::Timeout(_)
            | ar_forgejo::Error::Api {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}

/// Coalesce events naming the same revision until they can use a worker slot.
async fn enqueue(
    state: &AppState,
    deps: ForgejoDeps,
    revision: Revision,
    trigger: Trigger,
    first_attempt: Instant,
    duplicate: impl Future<Output = bool>,
) -> Result<(), CandidateRejection> {
    if !is_safe_repo_path_segment(&revision.owner)
        || !is_safe_repo_path_segment(&revision.repo)
        || revision.sha.is_empty()
        || !revision.sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return CandidateRejection::check_duplicate(duplicate).await;
    }
    let force = matches!(trigger, Trigger::FollowUp | Trigger::Submission(_));
    let pending_force = {
        let mut active = deps.review_candidates.active.lock().await;
        if active.len() >= MAX_CANDIDATES && !active.contains_key(&revision) {
            return Err(CandidateRejection::Full);
        }
        // Keep the slot (or coalescing target) available until the delivery is claimed.
        CandidateRejection::check_duplicate(duplicate).await?;
        if let Some(pending) = active.get_mut(&revision) {
            // A running watch may already have passed its final snapshot. Leave
            // the durable wakeup queued rather than acknowledge ambiguous coverage.
            if matches!(trigger, Trigger::Submission(_)) {
                return Err(CandidateRejection::Full);
            }
            if force {
                pending.force.store(true, Ordering::Relaxed);
            }
            pending.retry |= !matches!(trigger, Trigger::Push);
            return Ok(());
        }
        let pending_force = Arc::new(AtomicBool::new(force));
        let _prior = active.insert(
            revision.clone(),
            Pending {
                force: Arc::clone(&pending_force),
                retry: false,
            },
        );
        pending_force
    };
    let watch_state = state.clone();
    let mut submission = match trigger {
        Trigger::Submission(admitted) => Some(admitted),
        Trigger::FollowUp | Trigger::Push | Trigger::Transition => None,
    };
    tokio::spawn(async move {
        let mut started = first_attempt;
        loop {
            let outcome = watch(
                &watch_state,
                &deps.host,
                &revision,
                &pending_force,
                started,
                submission.is_some(),
            )
            .await;
            let mut active = deps.review_candidates.active.lock().await;
            let dispatched = matches!(outcome, WatchOutcome::Admitted(_));
            // Leave execution to the dispatcher and the durable drain; the
            // watcher still releases or retries its slot at admission.
            if let Some(admitted) = submission.take() {
                let _closed = admitted.send(outcome);
            }
            let retry = active
                .get_mut(&revision)
                .is_some_and(|pending| mem::take(&mut pending.retry));
            if !retry || (dispatched && !pending_force.load(Ordering::Relaxed)) {
                active.remove(&revision);
                break;
            }
            started = Instant::now();
        }
    });
    Ok(())
}

/// Check the live revision without relying on delivery metadata.
fn is_current(pr: &PullRequestSummary, revision: &Revision) -> bool {
    pr.state.eq_ignore_ascii_case("open") && pr.head.sha == revision.sha
}

/// `Err` is retryable, never an invitation to use default policy.
async fn load_policy(
    host: &Client,
    triggers: &TriggerHistory,
    revision: &Revision,
) -> Result<Option<Policy>, ()> {
    let pr = live_pr(host, revision).await?;
    if !is_current(&pr, revision) {
        return Ok(None);
    }
    let base = pr.base.ref_name.clone();
    let config = match triggers
        .load(host, &revision.owner, &revision.repo, &base)
        .await
        .policy
    {
        PolicyRead::Readable(config) => config,
        PolicyRead::Unreadable => return Err(()),
        PolicyRead::Invalid => {
            tracing::warn!(repo = %revision.repo, pr = revision.number, "Invalid Forgejo automatic review policy");
            return Ok(None);
        }
    };
    let policy = Policy { base, config };
    Ok(
        (policy.config.forgejo_trigger == ForgejoTrigger::Webhook && policy.permits(&pr, revision))
            .then_some(policy),
    )
}

/// Read PR metadata from the base repository.
async fn live_pr(host: &Client, revision: &Revision) -> Result<PullRequestSummary, ()> {
    host.get_pull_request(&revision.owner, &revision.repo, revision.number)
        .await
        .map_err(|error| {
            tracing::debug!(%error, "Could not read Forgejo PR metadata for admission");
        })
}

/// Every configured exact name must be present, and every matching instance must qualify.
fn requirements_met(policy: &AutomaticReview, signals: Vec<(String, ActionJobProgress)>) -> bool {
    let mut observed = HashSet::new();
    for (name, progress) in signals {
        let Some(requirement) = policy.required_checks.get(&name) else {
            continue;
        };
        if !matches!(
            (*requirement, progress),
            (_, ActionJobProgress::Passed)
                | (CheckRequirement::Complete, ActionJobProgress::Complete)
        ) {
            return false;
        }
        observed.insert(name);
    }
    observed.len() == policy.required_checks.len()
}

/// Poll live metadata and check evidence before proposing a review job.
async fn reconcile(host: &Client, revision: &Revision, policy: &Policy) -> Result<Readiness, ()> {
    let mut pr = live_pr(host, revision).await?;
    if !policy.permits(&pr, revision) {
        return Ok(Readiness::Obsolete);
    }
    if !policy.config.required_checks.is_empty() {
        let Ok(signals) = host
            .action_job_progress(
                &revision.owner,
                &revision.repo,
                revision.number,
                &revision.sha,
            )
            .await
        else {
            return Ok(Readiness::Waiting);
        };
        if !requirements_met(&policy.config, signals) {
            return Ok(Readiness::Waiting);
        }
        // CI reads can take time; don't use the PR snapshot taken before them.
        pr = live_pr(host, revision).await?;
        if !policy.permits(&pr, revision) {
            return Ok(Readiness::Obsolete);
        }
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
    Ok(Readiness::Ready(PreparedReview::new(job, pr)))
}

/// Reconcile once more under worker admission and report the outcome to the watch.
async fn admit(
    state: &AppState,
    host: &Arc<Client>,
    revision: &Revision,
    policy: &Policy,
    deadline: Instant,
    follow_up: &Arc<AtomicBool>,
    track_completion: bool,
) -> (Readiness, Option<oneshot::Receiver<()>>) {
    let worker_host = Arc::clone(host);
    let worker_triggers = Arc::clone(&state.forgejo_triggers);
    let worker_revision = revision.clone();
    let worker_policy = policy.clone();
    let pending_force = Arc::clone(follow_up);
    let (notify, result) = oneshot::channel();
    let key = PrKey {
        owner: revision.owner.clone(),
        pr_number: revision.number,
        repo: revision.repo.clone(),
    };
    let prepare: ReviewPreparation = Box::pin(async move {
        if notify.is_closed() || Instant::now() >= deadline {
            return None;
        }
        // Later edits may not be in the final snapshot; keep them pending.
        let force = pending_force.swap(false, Ordering::Relaxed);
        let checked = timeout(remaining(deadline).min(API_TIMEOUT), async {
            // A switch back to CI (or any changed policy) invalidates an old watch.
            if load_policy(&worker_host, &worker_triggers, &worker_revision)
                .await?
                .as_ref()
                != Some(&worker_policy)
            {
                return Ok(Readiness::Obsolete);
            }
            reconcile(&worker_host, &worker_revision, &worker_policy).await
        })
        .await;
        let outcome = match checked {
            Ok(Ok(readiness)) => readiness,
            _ => Readiness::Waiting,
        };
        match outcome {
            Readiness::Ready(mut review) => {
                review.job.force = force;
                notify
                    .send(Readiness::Ready(review.clone()))
                    .ok()
                    .map(|()| review)
            }
            Readiness::Obsolete | Readiness::Waiting => {
                if force {
                    pending_force.store(true, Ordering::Relaxed);
                }
                let _closed = notify.send(outcome);
                None
            }
        }
    });
    let receipt = if track_completion {
        let (complete, receipt) = oneshot::channel();
        state
            .dispatcher
            .dispatch_when_ready_with_completion(key, prepare, complete)
            .await;
        Some(receipt)
    } else {
        state.dispatcher.dispatch_when_ready(key, prepare).await;
        None
    };
    match timeout(remaining(deadline), result).await {
        Ok(Ok(outcome)) => (outcome, receipt),
        _ => (Readiness::Waiting, None),
    }
}

/// Remaining time, or zero after expiry.
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Increase delay without exceeding the polling cap.
fn backoff(delay: Duration) -> Duration {
    delay.max(SETTLE).saturating_mul(2).min(MAX_RETRY_DELAY)
}

/// Retry transient reads before establishing the trusted admission policy.
async fn wait_for_policy(
    host: &Client,
    triggers: &TriggerHistory,
    revision: &Revision,
    deadline: Instant,
) -> Option<Policy> {
    let mut delay = SETTLE;
    while !remaining(deadline).is_zero() {
        if let Ok(Ok(policy)) = timeout(
            remaining(deadline).min(API_TIMEOUT),
            load_policy(host, triggers, revision),
        )
        .await
        {
            return policy;
        }
        sleep(delay.min(remaining(deadline))).await;
        delay = backoff(delay);
    }
    None
}

/// Track one revision to admission, cancellation, or expiry.
async fn watch(
    state: &AppState,
    host: &Arc<Client>,
    revision: &Revision,
    pending_force: &Arc<AtomicBool>,
    started: Instant,
    track_completion: bool,
) -> WatchOutcome {
    let Some(deadline) = started.checked_add(WATCH_WINDOW) else {
        return WatchOutcome::Terminal;
    };
    let Some(policy) = wait_for_policy(host, &state.forgejo_triggers, revision, deadline).await
    else {
        return WatchOutcome::Terminal;
    };
    let mut delay = Duration::ZERO;
    let pending_id = if policy.config.required_checks.is_empty() {
        None
    } else {
        delay = SETTLE;
        update_wait_status(host, revision, None).await
    };
    let reason = loop {
        sleep(delay.min(remaining(deadline))).await;
        if remaining(deadline).is_zero() {
            break ReviewWaitEnd::TimedOut;
        }
        let checked = timeout(
            remaining(deadline).min(API_TIMEOUT),
            reconcile(host, revision, &policy),
        )
        .await;
        let (outcome, receipt) = match checked {
            Ok(Ok(Readiness::Ready(_))) => {
                admit(
                    state,
                    host,
                    revision,
                    &policy,
                    deadline,
                    pending_force,
                    track_completion,
                )
                .await
            }
            Ok(Ok(readiness)) => (readiness, None),
            _ => (Readiness::Waiting, None),
        };
        match outcome {
            Readiness::Ready(_) => {
                state.metrics.record_job_dispatched();
                return WatchOutcome::Admitted(receipt);
            }
            Readiness::Obsolete => break ReviewWaitEnd::Canceled,
            Readiness::Waiting => delay = backoff(delay),
        }
    };
    if let Some(id) = pending_id {
        update_wait_status(host, revision, Some((id, reason))).await;
    }
    WatchOutcome::Terminal
}

/// Publish an advisory status without blocking the watch on a failed write.
async fn update_wait_status(
    host: &Client,
    revision: &Revision,
    end: Option<(u64, ReviewWaitEnd)>,
) -> Option<u64> {
    match host
        .update_review_wait_status(&revision.owner, &revision.repo, &revision.sha, end)
        .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(repo = %revision.repo, pr = revision.number, %error, "Could not publish Forgejo wait status");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_trigger_history_does_not_veto_unrelated_legacy_callbacks() {
        let mut history = TriggerOptIns::default();
        let target = |index: usize| Target {
            base: "main".to_owned(),
            owner: "owner".to_owned(),
            repo: format!("repo-{index}"),
        };
        for index in 0..=MAX_TRIGGER_OPT_INS {
            assert!(history.observe(
                target(index),
                Instant::now(),
                &PolicyRead::Invalid,
                Some(true),
                true
            ));
        }
        let legacy = MAX_TRIGGER_OPT_INS + 1;
        let absent = PolicyRead::Readable(AutomaticReview::default());
        assert!(
            !history.observe(target(legacy), Instant::now(), &absent, None, false),
            "full history must not suppress unrelated legacy callbacks"
        );
        assert!(!history.observe(
            target(legacy),
            Instant::now(),
            &PolicyRead::Unreadable,
            None,
            false
        ));
        assert!(history.observe(
            target(0),
            Instant::now(),
            &PolicyRead::Unreadable,
            None,
            false
        ));
    }
}
