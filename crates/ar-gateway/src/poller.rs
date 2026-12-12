//! Background poller for bot mentions and replies to bot-owned review threads.
//!
//! Forgejo doesn't fire the `pull_request_review_comment` webhook
//! reliably for replies inside an inline review thread (gitea#26023),
//! and the `issue_comment` webhook covers top-level PR comments only.
//! So a periodic background task, for every PR in the review history,
//! lists both kinds of comment and dispatches any new `@<bot_name>`
//! mentions (plus the `@auto_review` compatibility alias) and replies in
//! bot-owned review threads through the chat handler. Endpoints polled per PR,
//! every cycle:
//!
//! - `GET /repos/{o}/{r}/issues/{n}/comments`: top-level conversation
//!   comments. Forgejo filters this list to plain comments, so it never
//!   contains inline review comments.
//! - `GET /repos/{o}/{r}/pulls/{n}/reviews`: the PR's review records.
//! - `GET /repos/{o}/{r}/pulls/{n}/reviews/{id}/comments`: the inline
//!   comments of each submitted (non-`PENDING`) review, which is where
//!   thread replies land.
//!
//! Per-cycle cost per PR: one issue-comments list, one reviews list,
//! and one comments list per submitted review that may hold inline
//! comments, so 2 + R requests where R is that review count (the first
//! two lists page at 50 entries, so very busy PRs cost a little more;
//! the review-comments endpoint is unpaginated, one request per review).
//! Reviews reporting `comments_count: 0` are not listed. Every other
//! review is re-listed each cycle because a thread reply may be attached
//! to the review that opened the thread rather than to a new review
//! record. Every PR in review history is polled, open or not, one after
//! another, so a PR with many reviews delays the rest of the pass; see
//! THREAT-MODEL T7 and the operator notes in `docs/OPERATIONS.md`.
//!
//! Cursor: one shared per-(repo, pr) [`CommentCursor`] covers both
//! sources. Forgejo issues comment ids from a single sequence, so ids
//! order comments reliably. The cursor is a watermark (every id at or
//! below it is handled, or existed before the bot first saw the PR) plus
//! the set of ids above it already claimed. The webhook path claims
//! through the same map (`claim_chat_comment`), and a claim records that
//! one id rather than raising the watermark, so a webhook claim on a
//! newer top-level mention never hides an older inline reply the poller
//! has not listed yet, and a comment seen by both paths dispatches at
//! most once. Each cycle merges both sources, dedups by id, claims new
//! mentions in ascending id order, then raises the watermark to the
//! highest id it listed. Cursors are in-memory; on first sight of a PR
//! (including after a gateway restart) the watermark is seeded to the
//! highest current comment id across both sources and nothing is
//! dispatched, so history is never reprocessed.
//!
//! Known gaps, each a missed reply and never an extra one:
//!
//! - Forgejo assigns a draft (`PENDING`) review comment its id when the
//!   draft is created, but the comment only becomes visible when the
//!   review is submitted. If a poll cycle raises the watermark in
//!   between, a mention in that draft arrives below it.
//! - Issue comments are listed before inline comments, so a top-level
//!   mention created while a cycle is listing reviews is not listed by
//!   that cycle, yet the cycle raises the watermark past it whenever a
//!   newer inline comment exists. Its `issue_comment` webhook then only
//!   rescues it if delivered before the cycle ends: a delivery that
//!   arrives after the watermark is raised is rejected by
//!   `claim_chat_comment` as already handled (the webhook path logs this
//!   at debug level), and a lost delivery drops it too.
//!
//! Bot's own comments are filtered out by login, so reading a comment
//! the bot itself posted doesn't trigger an infinite reply loop.

use crate::forgejo_review;
use crate::metrics::Metrics;
use crate::AppState;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use ar_chat::command::parse_chat_command;
use ar_chat::handler::CommandRoute;
use ar_chat::{ChatCommand, ChatContext, ChatError, ChatHandler};
use ar_forge::PrReviewComment;
use ar_forgejo::client::review_comment_order;
use ar_forgejo::Client as ForgejoClient;
use ar_index::LearningsStore;
use ar_llm::Router as LlmRouter;
use ar_orchestrator::review_history::{PrKey, ReviewHistory};
use ar_orchestrator::JobDispatcher;
use core::time::Duration;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use tokio::sync::{Mutex, OnceCell};
use tokio::time::{interval, MissedTickBehavior};

/// Default interval between polling runs. Operators can override
/// via `AR_POLL_INTERVAL_SECS`.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Upper bound on `CommentCursor::claimed` per PR. The poller normally
/// drains the set every cycle; the cap only matters when the poller is
/// disabled (webhook-only) or a PR keeps failing to poll. Overflow folds
/// the oldest claim into the watermark, which can only turn a later
/// dispatch into a skip, never into a duplicate.
const MAX_CLAIMED_ABOVE_WATERMARK: usize = 1024;

pub type SharedCommentCursors = Arc<Mutex<HashMap<PrKey, CommentCursor>>>;

/// The opening comment for a known review and diff anchor, with its sort key.
type ReviewThreadRoot<'comment> = Option<((i64, u64), &'comment PrReviewComment)>;

/// An inline review thread's anchor. Forgejo has no explicit "in reply to"
/// field on review comments, so a thread is identified by the file `path`
/// plus the diff line. Forgejo reports a new-side line as `position` and an
/// old-side line as `original_position`, leaving the other at zero, so the
/// pair names both the side and the line.
type ThreadAnchor<'comment> = (&'comment str, u64, u64);

/// Chat claimed from a comment before the poll watermark advances.
struct ClaimedChat<'comment> {
    /// Parsed mention or plain reply.
    command: ChatCommand,
    /// Comment that triggered chat.
    comment: &'comment PrReviewComment,
    /// Whether the comment came from an inline review.
    inline: bool,
    /// Bot-owned thread root within the same review, when verified.
    owned_root: Option<u64>,
    /// Route shared with webhook follow-up handling.
    route: Arc<OnceCell<CommandRoute>>,
}

/// Chat ownership and follow-up routing for a Forgejo comment.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
pub(crate) enum ChatClaim {
    /// This caller owns chat execution.
    Owned(Arc<OnceCell<CommandRoute>>),
    /// Another caller owns chat; its route may still need automatic capacity.
    Pending(Arc<OnceCell<CommandRoute>>),
    /// Another caller already selected a forced review.
    SelectedReReview,
    /// No chat action is recorded for this older comment.
    Skipped,
}

/// Per-PR chat dedup state shared by the webhook path and the poller.
///
/// `watermark` is a high-water mark: every comment id at or below it has
/// been handled (or predates the bot's first sight of the PR). `claimed`
/// holds ids above the watermark that were already dispatched. Keeping
/// claims as a set rather than raising the watermark means a webhook claim
/// on a newer top-level comment cannot hide an older inline reply that the
/// poller has not listed yet: the poller still sees the reply above the
/// watermark, claims it, and only then moves the watermark past both.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "Preserve the derived Debug field order for the public cursor type"
)]
pub struct CommentCursor {
    /// Highest comment ID already handled or skipped during seeding.
    watermark: u64,
    /// IDs above the watermark that have already been claimed.
    claimed: BTreeSet<u64>,
    /// Unfinished routes, shared even after the watermark advances.
    pending_routes: BTreeMap<u64, Arc<OnceCell<CommandRoute>>>,
    /// IDs selected for re-review, retained until this cursor is pruned or
    /// the gateway restarts. Completed ordinary routes need no record.
    selected_re_reviews: BTreeSet<u64>,
}

impl CommentCursor {
    /// Raise the watermark to `id` (never lower it) and drop the claims it
    /// now covers.
    fn advance_to(&mut self, id: u64) {
        if id > self.watermark {
            self.watermark = id;
            self.claimed = self.claimed.split_off(&id.saturating_add(1));
        }
    }

    /// A cursor whose watermark sits at `watermark`, with no claims above.
    #[inline]
    #[must_use = "The returned cursor starts at the requested watermark"]
    pub fn at(watermark: u64) -> Self {
        Self {
            watermark,
            claimed: BTreeSet::new(),
            pending_routes: BTreeMap::new(),
            selected_re_reviews: BTreeSet::new(),
        }
    }

    /// Claim an ID once, folding the oldest claims into the watermark if full.
    fn claim(&mut self, comment_id: u64) -> bool {
        if comment_id <= self.watermark || !self.claimed.insert(comment_id) {
            return false;
        }
        while self.claimed.len() > MAX_CLAIMED_ABOVE_WATERMARK {
            match self.claimed.pop_first() {
                Some(oldest) => self.advance_to(oldest),
                None => break,
            }
        }
        true
    }

    /// Every comment id at or below this has been handled.
    #[inline]
    #[must_use = "Reading the watermark does not modify the cursor"]
    pub fn watermark(&self) -> u64 {
        self.watermark
    }
}

/// Owns the per-PR comment-id cursor and the dependencies needed to
/// run one polling pass. Cheap to clone (everything is `Arc`).
#[derive(Clone)]
#[expect(
    clippy::module_name_repetitions,
    reason = "Preserve the public ChatPoller name"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "Preserve the drop order of caller-supplied dependencies"
)]
pub struct ChatPoller {
    /// Reads PR comments and posts chat replies.
    forgejo: Arc<ForgejoClient>,
    /// Routes model requests from the chat handler.
    llm: Arc<LlmRouter>,
    /// Stores and retrieves repository learnings for chat commands.
    learnings: Arc<dyn LearningsStore>,
    /// Supplies the list of PRs to poll.
    history: Arc<dyn ReviewHistory>,
    /// Queues review jobs requested by chat commands.
    dispatcher: Arc<dyn JobDispatcher>,
    /// Forgejo login used to skip the bot's own comments.
    #[expect(
        clippy::rc_buffer,
        reason = "Share the input String without copying its buffer"
    )]
    bot_login: Arc<String>,
    /// Configured mention name used by the chat parser and handler.
    #[expect(
        clippy::rc_buffer,
        reason = "Share the input String without copying its buffer"
    )]
    bot_name: Arc<String>,
    /// Per-PR cursors shared with the webhook handler.
    cursors: SharedCommentCursors,
    /// Optional. When wired, the poller increments cycle / failure /
    /// dispatch counters that the gateway exposes on `/metrics`.
    metrics: Option<Arc<Metrics>>,
    /// Signed webhook state, sharing its trusted automatic-admission capacity.
    automatic_admission: Option<AppState>,
}

impl ChatPoller {
    /// For tests: peek at the cursor a PR is parked on.
    #[cfg(test)]
    pub(crate) async fn cursor_for(&self, key: &PrKey) -> Option<u64> {
        self.cursors
            .lock()
            .await
            .get(key)
            .map(CommentCursor::watermark)
    }

    /// Resolve and dispatch one claimed chat comment.
    async fn dispatch_chat(
        &self,
        key: &PrKey,
        chat: ClaimedChat<'_>,
        roots: &HashMap<ThreadAnchor<'_>, u64>,
    ) {
        let ClaimedChat {
            comment,
            command,
            inline,
            owned_root,
            route,
        } = chat;
        let reply_to = owned_root.or_else(|| inline.then(|| thread_root_id(roots, comment)));
        let id = comment.id;
        let handler = ChatHandler {
            findings: self
                .automatic_admission
                .as_ref()
                .and_then(|state| state.findings.as_deref()),
            host: self.forgejo.as_ref(),
            llm: &self.llm,
            learnings: self.learnings.as_ref(),
            dispatcher: Some(Arc::clone(&self.dispatcher)),
        };
        let ctx = ChatContext {
            source_comment_id: Some(id),
            pr_author_login: None,
            owner: &key.owner,
            repo: &key.repo,
            issue_number: key.pr_number,
            commenter_login: &comment.user.login,
            bot_login: &self.bot_login,
            reply_to_comment_id: reply_to,
        };
        let selected = route
            .get_or_init(|| handler.resolve_route(&ctx, &command))
            .await;
        if selected.needs_automatic_admission() {
            self.schedule_automatic_route(key, id, &route).await;
        } else {
            finish_chat_route(&self.cursors, key, id, &route, false).await;
        }
        match handler
            .handle_resolved_observed(ctx, command, selected, |verb| {
                if let Some(state) = self.automatic_admission.as_ref() {
                    state.metrics.record_feedback(verb);
                }
            })
            .await
        {
            Ok(()) => {
                if let Some(metrics) = self.metrics.as_ref() {
                    metrics.record_poll_mention_dispatched();
                }
            }
            Err(error) => {
                if let Some(metrics) = self.metrics.as_ref() {
                    metrics.record_poll_chat_failure();
                }
                tracing::warn!(
                    repo = format!("{}/{}", key.owner, key.repo),
                    pr = key.pr_number,
                    comment = id,
                    %error,
                    "chat dispatch from poller failed",
                );
            }
        }
    }

    /// List the inline review-thread comments of every submitted review
    /// on the PR. Pending (draft) reviews are skipped: their comments are
    /// not visible to anyone but their author yet. Reviews that report
    /// `comments_count: 0` are skipped too: they hold no inline thread a
    /// reply could land in, and listing them every cycle would let anyone
    /// who can submit an empty review add a request per poll (T7).
    async fn list_inline_comments(
        &self,
        key: &PrKey,
    ) -> Result<Vec<(u64, PrReviewComment)>, PollerError> {
        let reviews = self
            .forgejo
            .list_pull_reviews(&key.owner, &key.repo, key.pr_number)
            .await
            .map_err(|error| PollerError::Forgejo(error.to_string()))?;
        let mut inline = Vec::new();
        for review in reviews
            .iter()
            .filter(|review| !review.state.eq_ignore_ascii_case("PENDING"))
            .filter(|review| review.comments_count != Some(0))
        {
            let comments = self
                .forgejo
                .list_pull_review_comments(&key.owner, &key.repo, key.pr_number, review.id)
                .await
                .map_err(|error| PollerError::Forgejo(error.to_string()))?;
            inline.extend(comments.into_iter().map(|comment| (review.id, comment)));
        }
        Ok(inline)
    }

    /// Cheap pre-filter: only dispatch comments that even mention us.
    /// Case-insensitive to match Forgejo's username semantics and the
    /// parser's own case-insensitive prefix check — otherwise a comment
    /// saying "@AUTO-REVIEW help" would be filtered out here even though
    /// the parser would accept it. Bytewise `windows()` so we don't
    /// allocate a lowercased copy of every comment body.
    fn mentions_bot(&self, body: &str) -> bool {
        let needle = format!("@{}", self.bot_name);
        let needle_bytes = needle.as_bytes();
        let compatibility_needle = (*self.bot_name == "auto-review").then_some(b"@auto_review");
        let body_bytes = body.as_bytes();
        body_bytes
            .windows(needle_bytes.len())
            .any(|window| window.eq_ignore_ascii_case(needle_bytes))
            || compatibility_needle.is_some_and(|alias| {
                body_bytes
                    .windows(alias.len())
                    .any(|window| window.eq_ignore_ascii_case(alias))
            })
    }

    #[inline]
    pub fn new(
        forgejo: Arc<ForgejoClient>,
        llm: Arc<LlmRouter>,
        learnings: Arc<dyn LearningsStore>,
        history: Arc<dyn ReviewHistory>,
        dispatcher: Arc<dyn JobDispatcher>,
        bot_login: impl Into<String>,
        bot_name: impl Into<String>,
    ) -> Self {
        Self {
            forgejo,
            llm,
            learnings,
            history,
            dispatcher,
            bot_login: Arc::new(bot_login.into()),
            bot_name: Arc::new(bot_name.into()),
            cursors: Arc::new(Mutex::new(HashMap::new())),
            metrics: None,
            automatic_admission: None,
        }
    }

    /// Run one polling pass: list every reviewed PR, fetch its
    /// review comments, dispatch new mentions and replies to bot-owned
    /// review threads through the chat handler.
    ///
    /// One failing PR doesn't abort the pass.
    ///
    /// # Errors
    ///
    /// Returns [`PollerError::History`] if fetching the PR list fails.
    #[inline]
    pub async fn poll_once(&self) -> Result<(), PollerError> {
        let known = match self.history.list_known().await {
            Ok(keys) => keys,
            Err(error) => {
                if let Some(metrics) = self.metrics.as_ref() {
                    metrics.record_poll_history_failure();
                }
                return Err(PollerError::History(error.to_string()));
            }
        };
        // Prune cursor entries for PRs that are no longer in
        // history (e.g. operator ran `auto_review reset-pr` or
        // `purge-history`). Without this, the cursors map grows
        // monotonically over the gateway's lifetime as the
        // history shrinks. Each entry is small but a long-running
        // deployment with thousands of historical PRs accumulates
        // dead cursors forever.
        let known_set: HashSet<&PrKey> = known.iter().collect();
        self.cursors
            .lock()
            .await
            .retain(|key, _| known_set.contains(key));
        drop(known_set);
        for key in known {
            self.retry_automatic_routes(&key).await;
            if let Err(error) = self.poll_pr(&key).await {
                if let Some(metrics) = self.metrics.as_ref() {
                    metrics.record_poll_pr_failure();
                }
                tracing::warn!(
                    repo = format!("{}/{}", key.owner, key.repo),
                    pr = key.pr_number,
                    %error,
                    "poll_pr failed; continuing with next PR",
                );
            }
        }
        if let Some(metrics) = self.metrics.as_ref() {
            metrics.record_poll_cycle();
        }
        Ok(())
    }

    /// Merge both comment sources, advance the cursor, and dispatch new chat for one PR.
    async fn poll_pr(&self, key: &PrKey) -> Result<(), PollerError> {
        let issue_comments = self
            .forgejo
            .list_pr_review_comments(&key.owner, &key.repo, key.pr_number)
            .await
            .map_err(|error| PollerError::Forgejo(error.to_string()))?;
        let inline_comments = self.list_inline_comments(key).await?;

        // One shared cursor covers both sources, so merge them and walk
        // the union in ascending id order before claiming anything.
        // Keyed by id, which also dedups a comment listed twice (for
        // example under two reviews). The review ID marks inline comments.
        let mut candidates: BTreeMap<u64, (&PrReviewComment, Option<u64>)> = BTreeMap::new();
        for comment in &issue_comments {
            candidates.entry(comment.id).or_insert((comment, None));
        }
        for entry in &inline_comments {
            candidates
                .entry(entry.1.id)
                .or_insert((&entry.1, Some(entry.0)));
        }
        let max_seen = candidates.keys().next_back().copied();

        // Distinguish "first sight of this PR" from "watermark 0
        // already recorded". On first sight, seed the watermark to
        // max(comment.id) WITHOUT dispatching; otherwise a bot restart
        // would re-fire every historical @-mention ("remember X",
        // "re-review", etc.) on the PR.
        let stored_watermark = self
            .cursors
            .lock()
            .await
            .get(key)
            .map(CommentCursor::watermark);
        let Some(watermark) = stored_watermark else {
            // First-sight seeding: record the highest historical id
            // across both sources without dispatching any historical
            // mentions. Keep the update monotonic: a webhook may have
            // claimed a newer comment while this poll was listing, and
            // seeding must not lower that shared watermark.
            advance_chat_cursor(&self.cursors, key.clone(), max_seen.unwrap_or(0)).await;
            return Ok(());
        };

        let roots_in_review = roots_in_review(&inline_comments);
        // Claim every new chat command in ascending id order. Claims are kept
        // per id, so one made by the webhook for a newer top-level comment
        // does not hide an older inline reply listed here.
        let mut to_dispatch = Vec::new();
        for (&id, &(comment, review_id)) in candidates.range(watermark.saturating_add(1)..) {
            // Case-insensitive to match the webhook handler's
            // is_bot_self. Forgejo logins are case-insensitively
            // unique but the wire format preserves the casing the
            // user registered with; an exact-match check here
            // would risk treating "Auto_review" comments from our
            // own bot as user comments and reply-looping.
            if comment.user.login.eq_ignore_ascii_case(&self.bot_login) {
                continue; // never reply to ourselves
            }
            let owned_root = review_id
                .and_then(|review| roots_in_review.get(&(review, thread_anchor(comment))))
                .and_then(|entry| entry.map(|(_, root)| root))
                .filter(|root| {
                    root.id != id && root.user.login.eq_ignore_ascii_case(&self.bot_login)
                })
                .map(|root| root.id);
            let parsed = if self.mentions_bot(&comment.body) {
                parse_chat_command(&comment.body, &self.bot_name)
            } else {
                ChatCommand::NotMentioned
            };
            let command = if parsed == ChatCommand::NotMentioned {
                if comment.user.is_bot || owned_root.is_none() || comment.body.trim().is_empty() {
                    continue;
                }
                ChatCommand::Freeform(comment.body.trim().to_owned())
            } else {
                parsed
            };
            if let ChatClaim::Owned(route) = claim_chat_route(&self.cursors, key.clone(), id).await
            {
                to_dispatch.push(ClaimedChat {
                    command,
                    comment,
                    inline: review_id.is_some(),
                    owned_root,
                    route,
                });
            }
        }
        // Everything listed this cycle is now handled, so move the
        // watermark past it and drop the per-id claims it covers. Issue
        // comments are listed before inline comments, so this can skip a
        // top-level mention created mid-cycle. Its issue_comment webhook
        // only rescues it if delivered before this point; a later
        // delivery falls below the watermark and is rejected (see the
        // module doc's known gaps).
        if let Some(highest_id) = max_seen {
            advance_chat_cursor(&self.cursors, key.clone(), highest_id).await;
        }

        // Thread roots are only needed for inline replies being answered;
        // build the anchor index once, over the deduplicated comments.
        let roots = if to_dispatch
            .iter()
            .any(|chat| chat.inline && chat.owned_root.is_none())
        {
            thread_roots(
                candidates
                    .values()
                    .filter(|&&(_, review_id)| review_id.is_some())
                    .map(|&(comment, _)| comment),
            )
        } else {
            HashMap::new()
        };

        for chat in to_dispatch {
            self.dispatch_chat(key, chat, &roots).await;
        }
        Ok(())
    }

    /// Retry resolved handoffs before reading comments; capacity failures must
    /// not disappear below the watermark or re-run classification or chat.
    async fn retry_automatic_routes(&self, key: &PrKey) {
        if self.automatic_admission.is_none() {
            return;
        }
        let pending: Vec<_> = self
            .cursors
            .lock()
            .await
            .get(key)
            .map_or_else(Vec::new, |cursor| {
                cursor
                    .pending_routes
                    .iter()
                    .filter_map(|(&id, route)| {
                        route
                            .get()
                            .filter(|selected| selected.needs_automatic_admission())
                            .map(|_| (id, Arc::clone(route)))
                    })
                    .collect()
            });
        for (id, route) in pending {
            self.schedule_automatic_route(key, id, &route).await;
        }
    }

    /// For tests: bypass the spawn loop and run one pass synchronously.
    #[cfg(test)]
    pub(crate) async fn run_once_for_tests(&self) -> Result<(), PollerError> {
        self.poll_once().await
    }

    /// Claim a resolved comment route and hand it off if the admission queue has room.
    async fn schedule_automatic_route(
        &self,
        key: &PrKey,
        id: u64,
        route: &Arc<OnceCell<CommandRoute>>,
    ) {
        let Some(state) = self.automatic_admission.as_ref() else {
            return;
        };
        let Some(deps) = state.forgejo.as_ref() else {
            return;
        };
        let Some(permit) = deps.review_candidates.reserve_comment() else {
            return;
        };
        if finish_chat_route(&self.cursors, key, id, route, true).await {
            forgejo_review::schedule_comment(
                state,
                deps.clone(),
                key.owner.clone(),
                key.repo.clone(),
                key.pr_number,
                permit,
            );
        }
    }

    /// Spawn the polling loop on the current tokio runtime. Runs
    /// forever; cancel the runtime to stop.
    #[inline]
    pub fn spawn(self, poll_interval: Duration) {
        tokio::spawn(async move {
            let mut ticker = interval(poll_interval);
            // Delay (not the default Burst) so a slow poll_once
            // doesn't trigger a thundering-herd of catch-up ticks.
            // For a polling bot where each cycle does N API calls,
            // burst-catchup amplifies pressure on Forgejo when it's
            // already slow. Delay realigns the schedule from the
            // previous tick so cycles stay spaced even after a
            // long poll.
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // Skip the immediate fire — wait one full interval so
            // gateway startup isn't doing webhook + poll work
            // simultaneously.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(error) = self.poll_once().await {
                    tracing::warn!(%error, "poll_once errored; retrying next interval");
                }
            }
        });
    }

    /// Enable draft re-review handoff through the same trusted Forgejo
    /// admission queue as signed webhooks. Use the served gateway state.
    #[inline]
    #[must_use = "the returned poller shares the trusted admission queue"]
    pub fn with_automatic_admission(mut self, state: AppState) -> Self {
        self.automatic_admission = Some(state);
        self
    }

    #[inline]
    #[must_use = "The returned poller uses the supplied shared cursors"]
    pub fn with_cursors(mut self, cursors: SharedCommentCursors) -> Self {
        self.cursors = cursors;
        self
    }

    /// Wire in the shared Metrics handle so poll outcomes flow to
    /// `/metrics`. Without it, the poller still functions but its
    /// progress is invisible to Prometheus.
    #[inline]
    #[must_use = "The returned poller records metrics with the supplied handle"]
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }
}

#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "Preserve the public PollerError name"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "Keep the existing discriminant order of the public error variants"
)]
pub enum PollerError {
    #[error("history: {0}")]
    History(String),
    #[error("forgejo: {0}")]
    Forgejo(String),
    #[error("chat: {0}")]
    Chat(String),
}

impl From<ChatError> for PollerError {
    #[inline]
    fn from(error: ChatError) -> Self {
        PollerError::Chat(error.to_string())
    }
}

/// Atomically claim a Forgejo chat comment id for one PR.
///
/// Returns `true` only for the first caller to claim `comment_id`.
/// Webhook handling and the poller use this same operation so a comment
/// observed through both paths is dispatched at most once. On first sight
/// of a PR the watermark is set to `comment_id`, so history older than the
/// first claimed comment is never replayed.
#[inline]
pub async fn claim_chat_comment(
    cursors: &SharedCommentCursors,
    key: PrKey,
    comment_id: u64,
) -> bool {
    let mut guard = cursors.lock().await;
    claim_comment(&mut guard, key, comment_id).1
}

/// Claim chat execution and share the route with a concurrent or late webhook.
/// A skipped comment with no recorded route may still trigger an automatic follow-up.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
pub(crate) async fn claim_chat_route(
    cursors: &SharedCommentCursors,
    key: PrKey,
    comment_id: u64,
) -> ChatClaim {
    let mut guard = cursors.lock().await;
    let (cursor, claimed) = claim_comment(&mut guard, key, comment_id);
    if claimed {
        let route = Arc::new(OnceCell::new());
        cursor.pending_routes.insert(comment_id, Arc::clone(&route));
        ChatClaim::Owned(route)
    } else if let Some(route) = cursor.pending_routes.get(&comment_id) {
        ChatClaim::Pending(Arc::clone(route))
    } else if cursor.selected_re_reviews.contains(&comment_id) {
        ChatClaim::SelectedReReview
    } else {
        ChatClaim::Skipped
    }
}

/// Complete a route and return whether the caller may schedule a follow-up.
/// An automatic re-review stays pending until a caller has reserved capacity.
/// Both direct and scheduled automatic re-reviews suppress later deliveries.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt uses shorthand for crate scope"
)]
pub(crate) async fn finish_chat_route(
    cursors: &SharedCommentCursors,
    key: &PrKey,
    comment_id: u64,
    route: &Arc<OnceCell<CommandRoute>>,
    reserved: bool,
) -> bool {
    let Some(selected) = route.get() else {
        return false;
    };
    let automatic = selected.needs_automatic_admission();
    if automatic && !reserved {
        return false;
    }
    let mut guard = cursors.lock().await;
    let Some(cursor) = guard.get_mut(key) else {
        return false;
    };
    if cursor
        .pending_routes
        .get(&comment_id)
        .is_some_and(|pending| Arc::ptr_eq(pending, route))
    {
        cursor.pending_routes.remove(&comment_id);
        if selected.is_re_review() {
            cursor.selected_re_reviews.insert(comment_id);
            return automatic;
        }
    }
    // Ordinary comment follow-ups still belong to the signed webhook,
    // even if the poller had already finished its unrelated chat work.
    reserved && !selected.is_re_review()
}

/// Claim an ID under the cursor lock, seeding the watermark on first sight.
fn claim_comment(
    cursors: &mut HashMap<PrKey, CommentCursor>,
    key: PrKey,
    comment_id: u64,
) -> (&mut CommentCursor, bool) {
    match cursors.entry(key) {
        Entry::Vacant(slot) => (slot.insert(CommentCursor::at(comment_id)), true),
        Entry::Occupied(slot) => {
            let cursor = slot.into_mut();
            let claimed = cursor.claim(comment_id);
            (cursor, claimed)
        }
    }
}

/// Raise a PR's watermark to `max_seen`, creating the entry if needed.
/// Never lowers it, so a webhook claim made while the poller was listing
/// is kept.
async fn advance_chat_cursor(cursors: &SharedCommentCursors, key: PrKey, max_seen: u64) {
    let mut guard = cursors.lock().await;
    guard.entry(key).or_default().advance_to(max_seen);
}

/// Extract the file and diff-line pair that identifies an inline thread.
fn thread_anchor(comment: &PrReviewComment) -> ThreadAnchor<'_> {
    (
        comment.path.as_str(),
        comment.position,
        comment.original_position,
    )
}

/// Native replies share the original review and diff anchor. Scope roots to
/// that review before admitting chat without a mention. A missing timestamp
/// prevents confirming which comment opened that thread.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "Compare borrowed timestamps without moving the stored candidate"
)]
fn roots_in_review(
    inline: &[(u64, PrReviewComment)],
) -> HashMap<(u64, ThreadAnchor<'_>), ReviewThreadRoot<'_>> {
    let mut roots = HashMap::new();
    for entry in inline {
        let comment = &entry.1;
        let anchor = thread_anchor(comment);
        if anchor.0.is_empty() || (anchor.1 == 0) == (anchor.2 == 0) {
            continue;
        }
        let candidate = review_comment_order(comment).map(|order| (order, comment));
        roots
            .entry((entry.0, anchor))
            .and_modify(|root| {
                if let (Some((existing_order, _)), Some((new_order, _))) = (&*root, &candidate) {
                    if new_order < existing_order {
                        *root = candidate;
                    }
                } else {
                    *root = None;
                }
            })
            .or_insert(candidate);
    }
    roots
}

/// Lowest comment id per thread anchor across all of a PR's reviews, built
/// in one pass so finding roots stays linear in the comment count.
fn thread_roots<'comment, I>(all_inline: I) -> HashMap<ThreadAnchor<'comment>, u64>
where
    I: IntoIterator<Item = &'comment PrReviewComment>,
{
    let mut roots: HashMap<ThreadAnchor<'comment>, u64> = HashMap::new();
    for comment in all_inline {
        roots
            .entry(thread_anchor(comment))
            .and_modify(|root| *root = (*root).min(comment.id))
            .or_insert(comment.id);
    }
    roots
}

/// Root comment id of the inline review thread `comment` belongs to: the
/// lowest id with the same anchor across all of the PR's reviews, which is
/// the comment that opened the thread. Returns the comment's own id when it
/// is the earliest in its thread.
fn thread_root_id(roots: &HashMap<ThreadAnchor<'_>, u64>, comment: &PrReviewComment) -> u64 {
    roots
        .get(&thread_anchor(comment))
        .map_or(comment.id, |&root| root.min(comment.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, AppState, ChatDeps};
    use ::hmac::{Hmac, KeyInit as _, Mac as _};
    use ar_index::InMemoryLearningsStore;
    use ar_llm::testing::ScriptedProvider;
    use ar_llm::Router;
    use ar_orchestrator::review_history::InMemoryReviewHistory;
    use ar_orchestrator::{NoOpDispatcher, ReviewJob};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use sha2::Sha256;
    use std::sync::Mutex as StdMutex;
    use tokio::time::sleep;
    use tower::ServiceExt as _;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate};

    type HmacSha256 = Hmac<Sha256>;

    /// Records every job dispatched via the `JobDispatcher` trait.
    /// Used by the re-review test to confirm a poll-driven `@... re-review`
    /// queues a fresh review job.
    struct RecordingDispatcher {
        seen: StdMutex<Vec<ReviewJob>>,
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

    fn key(owner: &str, repo: &str, pr: u64) -> PrKey {
        PrKey {
            owner: owner.into(),
            repo: repo.into(),
            pr_number: pr,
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
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn issue_comment_payload(id: u64, action: &str, body: &str, sender: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": action,
            "comment": {"id": id, "body": body, "user": {"login": sender, "id": 1}},
            "issue": {
                "number": 1,
                "title": "x",
                "pull_request": {"html_url": "https://forge/alice/widgets/pulls/1"}
            },
            "repository": {
                "name": "widgets", "full_name": "alice/widgets", "default_branch": "main",
                "owner": {"login": "alice", "id": 99}
            },
            "sender": {"login": sender, "id": 1}
        }))
        .unwrap()
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn re_review_issue_comment_request() -> Request<Body> {
        let body = issue_comment_payload(9, "created", "@auto_review re-review", "bob");
        let sig = sign("s", &body);
        Request::post("/webhooks/forgejo")
            .header("x-forgejo-event", "issue_comment")
            .header("x-forgejo-signature", sig)
            .body(Body::from(body))
            .unwrap()
    }

    #[expect(
        clippy::expect_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn poller_for(
        server: &MockServer,
        history: Arc<InMemoryReviewHistory>,
        dispatcher: Arc<dyn JobDispatcher>,
    ) -> ChatPoller {
        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").expect("client"));
        let llm = Arc::new(Router::new());
        let learnings: Arc<dyn LearningsStore> = Arc::new(InMemoryLearningsStore::new());
        ChatPoller::new(
            forgejo,
            llm,
            learnings,
            history,
            dispatcher,
            "auto_review",
            "auto_review",
        )
    }

    #[expect(
        clippy::expect_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn hyphenated_identity_poller_for(
        server: &MockServer,
        history: Arc<InMemoryReviewHistory>,
        dispatcher: Arc<dyn JobDispatcher>,
    ) -> ChatPoller {
        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").expect("client"));
        let llm = Arc::new(Router::new());
        let learnings: Arc<dyn LearningsStore> = Arc::new(InMemoryLearningsStore::new());
        ChatPoller::new(
            forgejo,
            llm,
            learnings,
            history,
            dispatcher,
            "auto-review",
            "auto-review",
        )
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    async fn poll_once_with_no_known_prs_does_nothing() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let poller = poller_for(&server, Arc::clone(&history), Arc::new(NoOpDispatcher));
        poller.run_once_for_tests().await.expect("ok");
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn first_poll_seeds_cursor_to_max_id_without_dispatching_old_comments() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // Two pre-existing comments; one is a `re-review` mention.
        // On the first poll we MUST set the cursor to max(id) = 7
        // and NOT dispatch — first run = "discover what already
        // exists, mark as seen". A bug here would make a bot
        // restart re-fire every historical mention against PRs
        // already in the review history.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 3_i32, "body": "looks good", "user": {"login": "carol"}},
                {"id": 7_i32, "body": "@auto_review re-review", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        // Mock the PR fetch + comment-post too: if first-poll
        // dispatch were broken, the chat handler's handle_re_review
        // path would otherwise short-circuit on Forgejo 404 before
        // reaching the dispatcher and the assertion below would
        // pass for the wrong reason.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "",
                "draft": false,
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 1_i32})),
            )
            .mount(&server)
            .await;

        // Use a recording dispatcher so we can assert no dispatch
        // happened. ReReview is the chat command that goes through
        // the dispatcher, so it's the right canary for "did the
        // poller fire any historical mentions on first sight".
        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let poller = poller_for(
            &server,
            history,
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        poller.run_once_for_tests().await.expect("ok");
        // Cursor advanced past every existing comment.
        assert_eq!(poller.cursor_for(&pr_key).await, Some(7));
        // CRITICAL: nothing dispatched. Re-firing historical
        // mentions on bot restart is a real footgun (`re-review` x
        // N would burn LLM tokens; `remember X` x N would store
        // dupes).
        assert!(
            dispatcher.seen.lock().unwrap().is_empty(),
            "first poll must not dispatch historical mentions"
        );
    }

    #[tokio::test]
    async fn first_sight_seeding_never_lowers_already_claimed_cursor() {
        let cursors: SharedCommentCursors = Arc::new(Mutex::new(HashMap::new()));
        let pr_key = key("alice", "widgets", 1);

        assert!(claim_chat_comment(&cursors, pr_key.clone(), 9).await);
        advance_chat_cursor(&cursors, pr_key.clone(), 5).await;

        assert_eq!(
            cursors
                .lock()
                .await
                .get(&pr_key)
                .map(CommentCursor::watermark),
            Some(9)
        );
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn second_poll_dispatches_new_mentions_only() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // Round 1 returns one pre-existing mention; round 2 returns
        // one *new* mention plus the same old one.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 5_i32, "body": "old chatter, no mention", "user": {"login": "carol"}}
            ])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 5_i32, "body": "old chatter, no mention", "user": {"login": "carol"}},
                {"id": 9_i32, "body": "@auto_review re-review", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        // Round 2 → re-review handler fetches the PR.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "",
                "draft": false,
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        // Round 2 → re-review handler posts a confirmation comment.
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = poller_for(&server, history, dispatcher_dyn);

        // First pass: cursor seeds to 5, no dispatch.
        poller.run_once_for_tests().await.expect("ok");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(5));
        assert!(dispatcher.seen.lock().unwrap().is_empty());

        // Second pass: comment 9 is new → dispatched as re-review.
        poller.run_once_for_tests().await.expect("ok");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(9));
        let seen = dispatcher.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].pr_number, 1);
        assert_eq!(seen[0].head_sha, "newsha");
        assert!(seen[0].force);
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn top_level_re_review_seen_by_webhook_and_poller_dispatches_once() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // Seed the poller cursor before the new top-level PR comment exists.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // The next poll sees the same top-level comment that Forgejo already
        // delivered through the issue_comment webhook.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 9_i32, "body": "@auto_review re-review", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "review this",
                "draft": false,
                "state": "open",
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").expect("client"));
        let llm = Arc::new(Router::new());
        let learnings: Arc<dyn LearningsStore> = Arc::new(InMemoryLearningsStore::new());
        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = ChatPoller::new(
            Arc::clone(&forgejo),
            Arc::clone(&llm),
            Arc::clone(&learnings),
            history,
            Arc::clone(&dispatcher_dyn),
            "auto_review",
            "auto_review",
        );

        poller.run_once_for_tests().await.expect("seed cursor");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(0));

        let app = build_router(
            AppState::new("s", dispatcher_dyn)
                .with_chat(ChatDeps {
                    forgejo,
                    llm,
                    learnings,
                })
                .with_chat_comment_cursors(Arc::clone(&poller.cursors)),
        );
        let req = re_review_issue_comment_request();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        for _ in 0_i32..20_i32 {
            if dispatcher.seen.lock().unwrap().len() == 1 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            dispatcher.seen.lock().unwrap().len(),
            1,
            "issue_comment webhook should dispatch the re-review once before polling"
        );

        poller
            .run_once_for_tests()
            .await
            .expect("poll fallback pass");

        #[expect(
            clippy::semicolon_outside_block,
            reason = "Scope the fixture lock before awaiting the cursor; moving the semicolon would trigger semicolon_inside_block"
        )]
        {
            let seen = dispatcher.seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "the same top-level re-review comment must not dispatch through both webhook and poller"
            );
            assert_eq!(seen[0].pr_number, 1);
            assert_eq!(seen[0].head_sha, "newsha");
            assert!(seen[0].force);
        }
        assert_eq!(poller.cursor_for(&pr_key).await, Some(9));
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn top_level_re_review_seen_by_poller_then_delayed_webhook_dispatches_once() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // First poll seeds an empty cursor; second poll sees the new
        // top-level PR comment before Forgejo delivers its delayed
        // issue_comment webhook.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 9_i32, "body": "@auto_review re-review", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "review this",
                "draft": false,
                "state": "open",
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let forgejo = Arc::new(ForgejoClient::new(&server.uri(), "tok").expect("client"));
        let llm = Arc::new(Router::new());
        let learnings: Arc<dyn LearningsStore> = Arc::new(InMemoryLearningsStore::new());
        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = ChatPoller::new(
            Arc::clone(&forgejo),
            Arc::clone(&llm),
            Arc::clone(&learnings),
            history,
            Arc::clone(&dispatcher_dyn),
            "auto_review",
            "auto_review",
        );

        poller.run_once_for_tests().await.expect("seed cursor");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(0));
        poller
            .run_once_for_tests()
            .await
            .expect("poller dispatches new top-level comment");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(9));
        assert_eq!(
            dispatcher.seen.lock().unwrap().len(),
            1,
            "poller should dispatch the re-review once before the delayed webhook"
        );

        let app = build_router(
            AppState::new("s", dispatcher_dyn)
                .with_chat(ChatDeps {
                    forgejo,
                    llm,
                    learnings,
                })
                .with_chat_comment_cursors(Arc::clone(&poller.cursors)),
        );
        let req = re_review_issue_comment_request();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        for _ in 0_i32..20_i32 {
            if dispatcher.seen.lock().unwrap().len() > 1 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }

        let seen = dispatcher.seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "a delayed issue_comment webhook for a comment already dispatched by the poller must not queue a second forced review"
        );
        assert_eq!(seen[0].pr_number, 1);
        assert_eq!(seen[0].head_sha, "newsha");
        assert!(seen[0].force);
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn comments_authored_by_the_bot_itself_are_skipped() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // First poll seeds cursor; no comments yet.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Second poll: a bot-authored comment that mentions itself.
        // Must not loop.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 11_i32, "body": "@auto_review autofix posted 1 patch", "user": {"login": "auto_review"}}
            ])))
            .mount(&server)
            .await;

        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = poller_for(&server, history, dispatcher_dyn);
        poller.run_once_for_tests().await.expect("seed");
        poller.run_once_for_tests().await.expect("ok");

        // Cursor advanced past the bot's own comment.
        assert_eq!(poller.cursor_for(&pr_key).await, Some(11));
        // But no dispatch occurred — we filtered the bot out.
        assert!(dispatcher.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn hyphenated_bot_identity_poller_dispatches_temporary_alias_and_filters_self_comments() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 10_i32, "body": "@auto-review re-review", "user": {"login": "auto-review"}},
                {"id": 11_i32, "body": "@auto_review re-review", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "",
                "draft": false,
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = hyphenated_identity_poller_for(&server, history, dispatcher_dyn);

        poller.run_once_for_tests().await.expect("seed");
        poller
            .run_once_for_tests()
            .await
            .expect("dispatch user mention");

        assert_eq!(poller.cursor_for(&pr_key).await, Some(11));
        let seen = dispatcher.seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "poller must ignore the hyphenated bot's own comment and dispatch the user-authored temporary @auto_review alias while configured as auto-review"
        );
        assert_eq!(seen[0].head_sha, "newsha");
        assert!(seen[0].force);
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    async fn poll_metrics_count_cycles_and_pr_failures() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let k_bad = key("alice", "broken", 1);
        let k_good = key("alice", "widgets", 2);
        history.record(&k_bad, "x").await.unwrap();
        history.record(&k_good, "y").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/broken/issues/1/comments"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/2/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let metrics = Arc::new(Metrics::new());
        let dispatcher = Arc::new(NoOpDispatcher);
        let poller = poller_for(&server, history, dispatcher).with_metrics(Arc::clone(&metrics));
        poller.run_once_for_tests().await.expect("ok");
        poller.run_once_for_tests().await.expect("ok");

        let out = metrics.render();
        // Two complete cycles ran.
        assert!(out.contains("auto_review_poll_cycles_total 2\n"), "{out}");
        // The broken PR failed both cycles.
        assert!(
            out.contains("auto_review_poll_pr_failures_total 2\n"),
            "{out}"
        );
        // Nothing dispatched (no mentions).
        assert!(
            out.contains("auto_review_poll_mentions_dispatched_total 0\n"),
            "{out}"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn poll_metrics_count_dispatched_mentions() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // First poll: empty, seeds cursor to 0.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Second poll: a `help` mention. The chat handler posts a
        // confirmation comment to /issues/<n>/comments.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 9_i32, "body": "@auto_review help", "user": {"login": "bob"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let metrics = Arc::new(Metrics::new());
        let dispatcher = Arc::new(NoOpDispatcher);
        let poller = poller_for(&server, history, dispatcher).with_metrics(Arc::clone(&metrics));
        poller.run_once_for_tests().await.expect("seed");
        poller.run_once_for_tests().await.expect("dispatch");

        let out = metrics.render();
        assert!(out.contains("auto_review_poll_cycles_total 2\n"));
        assert!(out.contains("auto_review_poll_pr_failures_total 0\n"));
        assert!(out.contains("auto_review_poll_mentions_dispatched_total 1\n"));
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn forgejo_error_on_one_pr_does_not_abort_the_pass() {
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let k_bad = key("alice", "broken", 1);
        let k_good = key("alice", "widgets", 2);
        history.record(&k_bad, "x").await.unwrap();
        history.record(&k_good, "y").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/broken/issues/1/comments"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/2/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 3_i32, "body": "no mention", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;

        let dispatcher = Arc::new(NoOpDispatcher);
        let poller = poller_for(&server, history, dispatcher);
        // Top-level call returns Ok despite the per-PR failure on
        // the broken repo; the good PR's cursor still advances.
        poller.run_once_for_tests().await.expect("ok");
        assert_eq!(poller.cursor_for(&k_good).await, Some(3));
        assert_eq!(poller.cursor_for(&k_bad).await, None);
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn cursors_for_purged_prs_are_pruned_at_next_poll() {
        // Without prune: the cursors map grows monotonically over
        // the gateway's lifetime as the history shrinks (e.g.
        // operator running `auto_review reset-pr` or
        // `purge-history`). Each entry is small but accumulates.
        let server = MockServer::start().await;
        mount_no_reviews(&server).await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 5_i32, "body": "noise", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;

        let dispatcher = Arc::new(NoOpDispatcher);
        let poller = poller_for(&server, Arc::clone(&history), dispatcher);
        // First poll seeds the cursor for this PR.
        poller.run_once_for_tests().await.expect("ok");
        assert_eq!(poller.cursor_for(&pr_key).await, Some(5));

        // Operator clears the PR from history (e.g. via
        // `auto_review reset-pr`).
        history.clear(&pr_key).await.unwrap();

        // Next poll: history.list_known() returns empty, so the
        // cursor for this PR should be pruned.
        poller.run_once_for_tests().await.expect("ok");
        assert_eq!(
            poller.cursor_for(&pr_key).await,
            None,
            "cursor for purged PR must be removed from the in-memory map"
        );
    }

    /// The poller also walks `pulls/{n}/reviews`. Tests that only exercise
    /// top-level conversation comments mount an empty reviews list for
    /// every PR so the inline-review walk finds nothing.
    async fn mount_no_reviews(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/v1/repos/[^/]+/[^/]+/pulls/\d+/reviews$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(server)
            .await;
    }

    /// An inline comment on the new side of the diff: Forgejo reports its
    /// line as `position` and leaves `original_position` at 0.
    #[expect(
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn inline(id: u64, path: &str, position: u64) -> ar_forge::PrReviewComment {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "body": "",
            "user": {"login": "bob"},
            "path": path,
            "position": position,
            "original_position": 0
        }))
        .unwrap()
    }

    /// An inline comment on the old side of the diff: Forgejo reports its
    /// line as `original_position` and leaves `position` at 0.
    #[expect(
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn inline_old_side(id: u64, path: &str, original_position: u64) -> ar_forge::PrReviewComment {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "body": "",
            "user": {"login": "bob"},
            "path": path,
            "position": 0,
            "original_position": original_position
        }))
        .unwrap()
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn thread_root_is_the_earliest_comment_even_in_another_review() {
        // Review 1 holds the bot finding (10); review 2 holds the reply (12).
        let all = vec![inline(12, "src/lib.rs", 4), inline(10, "src/lib.rs", 4)];
        assert_eq!(thread_root_id(&thread_roots(&all), &all[0]), 10);
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn thread_root_of_the_earliest_comment_is_itself() {
        let all = vec![inline(10, "src/lib.rs", 4), inline(12, "src/lib.rs", 4)];
        assert_eq!(thread_root_id(&thread_roots(&all), &all[0]), 10);
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn thread_root_separates_threads_at_different_positions_on_one_path() {
        let all = vec![
            inline_old_side(10, "src/lib.rs", 4),
            inline_old_side(11, "src/lib.rs", 9),
            inline_old_side(12, "src/lib.rs", 4),
            inline_old_side(13, "src/lib.rs", 9),
            inline_old_side(5, "src/main.rs", 9),
        ];
        assert_eq!(thread_root_id(&thread_roots(&all), &all[3]), 11);
        assert_eq!(thread_root_id(&thread_roots(&all), &all[2]), 10);
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn thread_root_separates_new_side_threads_at_different_lines_on_one_path() {
        // Both threads are on the new side, so `original_position` is 0 for
        // every comment; only `position` tells the threads apart.
        let all = vec![
            inline(10, "src/lib.rs", 4),
            inline(11, "src/lib.rs", 20),
            inline(12, "src/lib.rs", 20),
        ];
        assert_eq!(thread_root_id(&thread_roots(&all), &all[2]), 11);
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn thread_root_separates_old_side_and_new_side_threads_at_the_same_line() {
        let all = vec![
            inline(10, "src/lib.rs", 4),
            inline_old_side(11, "src/lib.rs", 4),
            inline_old_side(12, "src/lib.rs", 4),
        ];
        assert_eq!(thread_root_id(&thread_roots(&all), &all[2]), 11);
    }

    #[test]
    fn a_newer_claim_does_not_block_an_older_id_above_the_watermark() {
        let mut cursor = CommentCursor::at(10);
        assert!(cursor.claim(20));
        assert!(cursor.claim(12));
        assert!(!cursor.claim(12));
        assert!(!cursor.claim(20));
        assert!(!cursor.claim(10));
    }

    #[test]
    fn advancing_the_watermark_drops_the_claims_it_covers() {
        let mut cursor = CommentCursor::at(10);
        assert!(cursor.claim(12));
        assert!(cursor.claim(20));
        cursor.advance_to(15);
        assert_eq!(cursor.watermark(), 15);
        assert_eq!(cursor.claimed, BTreeSet::from([20]));
        cursor.advance_to(5);
        assert_eq!(cursor.watermark(), 15, "the watermark never moves down");
        assert!(!cursor.claim(20));
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    fn claim_overflow_folds_the_oldest_claim_into_the_watermark() {
        let mut cursor = CommentCursor::at(0);
        for id in 1..=(u64::try_from(MAX_CLAIMED_ABOVE_WATERMARK).unwrap() + 1) {
            assert!(cursor.claim(id));
        }
        assert_eq!(cursor.claimed.len(), MAX_CLAIMED_ABOVE_WATERMARK);
        assert_eq!(cursor.watermark(), 1);
        assert!(!cursor.claim(1), "a folded claim still blocks a repeat");
    }

    /// Mount the PR reviews list for `alice/widgets` PR `pr`.
    async fn mount_reviews(server: &MockServer, repo: &str, pr: u64, reviews: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/repos/alice/{repo}/pulls/{pr}/reviews"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(reviews))
            .mount(server)
            .await;
    }

    async fn mount_review_comments(
        server: &MockServer,
        repo: &str,
        pr: u64,
        review_id: u64,
        comments: serde_json::Value,
    ) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/repos/alice/{repo}/pulls/{pr}/reviews/{review_id}/comments"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .mount(server)
            .await;
    }

    fn bot_finding() -> serde_json::Value {
        serde_json::json!({
            "id": 10,
            "body": "**warning**: this unwraps a fallible parse",
            "created_at": "2026-11-20T02:00:00+02:00",
            "user": {"login": "auto-review"},
            "path": "src/lib.rs",
            "position": 4,
            "original_position": 0
        })
    }

    fn help_reply() -> serde_json::Value {
        serde_json::json!({
            "id": 12,
            "body": "@auto-review help",
            "user": {"login": "bob"},
            "path": "src/lib.rs",
            "position": 4,
            "original_position": 0
        })
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "The mocked provider and poll cycles must succeed before checking replies"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the repository spelling"
    )]
    async fn forgejo_implicit_approval_checks_the_bots_authenticated_login() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        history
            .record(&key("alice", "widgets", 1), "deadbeef")
            .await
            .expect("record the current review");
        let phase = Arc::new(AtomicUsize::new(0));
        mount_implicit_approval_thread(&server, &phase).await;
        let comments_path = "/api/v1/repos/alice/widgets/issues/1/comments";
        Mock::given(method("POST"))
            .and(path(comments_path))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;
        let poller = ChatPoller::new(
            Arc::new(ForgejoClient::new(&server.uri(), "tok").expect("Forgejo client")),
            Arc::new(Router::new().with(
                ar_llm::ModelTier::Cheap,
                Arc::new(ScriptedProvider::new(vec![
                    r#"{"intent":"approval_request"}"#,
                ])),
            )),
            Arc::new(InMemoryLearningsStore::new()),
            history,
            Arc::new(RecordingDispatcher {
                seen: StdMutex::new(Vec::new()),
            }),
            "auto-review",
            "review-mention",
        );
        poller
            .run_once_for_tests()
            .await
            .expect("prime poll cursor");
        phase.store(1, Ordering::SeqCst);
        poller
            .run_once_for_tests()
            .await
            .expect("poll plain approval reply");
        let requests = server.received_requests().await.expect("captured requests");
        assert!(!requests.iter().any(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/api/v1/repos/alice/widgets/pulls/1/reviews"
        }));
        assert!(
            requests.iter().any(|request| {
                request.url.path() == comments_path
                    && request.body_json::<serde_json::Value>().is_ok_and(|body| {
                        body.get("body")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|message| {
                                message.contains("Only users listed under")
                                    && message.contains("override_approvers")
                            })
                    })
            }),
            "the unauthorized approval request should receive the override permission response"
        );
    }

    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the repository spelling"
    )]
    async fn mount_implicit_approval_thread(server: &MockServer, phase: &Arc<AtomicUsize>) {
        let pull_path = "/api/v1/repos/alice/widgets/pulls/1";
        for (api_path, body) in [
            ("/api/v1/version", serde_json::json!({"version": "18.0.0"})),
            (
                "/api/v1/user",
                serde_json::json!({"id": 42_i32, "login": "auto-review"}),
            ),
            (
                "/api/v1/repos/alice/widgets/issues/1/comments",
                serde_json::json!([]),
            ),
            (
                pull_path,
                serde_json::json!({
                    "number": 1_i32, "state": "open", "draft": false, "title": "Improve parsing",
                    "head": {"ref": "topic", "sha": "deadbeef"},
                    "base": {"ref": "main", "sha": "cafef00d"}
                }),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(api_path))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }
        let review_stage = Arc::clone(phase);
        Mock::given(method("GET"))
            .and(path(format!("{pull_path}/reviews")))
            .respond_with(move |_: &MockRequest| {
                ResponseTemplate::new(200)
                    .insert_header("x-total-count", "2")
                    .set_body_json(serde_json::json!([
                        {"id": 1_i32, "state": "COMMENT", "comments_count": 1_usize.saturating_add(review_stage.load(Ordering::SeqCst)), "user": {"login": "auto-review"}},
                        {"id": 2_i32, "state": "REQUEST_CHANGES", "comments_count": 0_i32, "user": {"login": "auto-review"}}
                    ]))
            })
            .mount(server)
            .await;
        mount_review_comments(server, "widgets", 1, 2, serde_json::json!([])).await;
        let reply_stage = Arc::clone(phase);
        Mock::given(method("GET"))
            .and(path(format!("{pull_path}/reviews/1/comments")))
            .respond_with(move |_: &MockRequest| {
                let root = serde_json::json!({
                    "id": 10_i32, "body": "**warning**: this unwraps a fallible parse",
                    "created_at": "2026-11-20T00:00:00Z",
                    "path": "src/lib.rs", "position": 4_i32, "original_position": 0_i32,
                    "pull_request_review_id": 1_i32, "user": {"id": 42_i32, "login": "auto-review"}
                });
                let mut comments = vec![root];
                if reply_stage.load(Ordering::SeqCst) == 1 {
                    comments.push(serde_json::json!({
                        "id": 12_i32, "body": "Please approve the change.",
                        "created_at": "2026-11-20T00:00:01Z",
                        "path": "src/lib.rs", "position": 4_i32, "original_position": 0_i32,
                        "pull_request_review_id": 1_i32, "user": {"id": 43_i32, "login": "bob"}
                    }));
                }
                ResponseTemplate::new(200).set_body_json(comments)
            })
            .mount(server)
            .await;
    }

    #[tokio::test]
    #[expect(
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the repository spelling"
    )]
    async fn forgejo_owned_thread_replies_keep_working_after_return_to_draft() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();
        let comments_path = "/api/v1/repos/alice/widgets/issues/1/comments";
        Mock::given(method("GET"))
            .and(path(comments_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(comments_path))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let phase = Arc::new(AtomicUsize::new(0));
        mount_plain_inline_replies(&server, &phase).await;

        let provider = Arc::new(ScriptedProvider::new(vec![
            r#"{"intent":"question"}"#,
            "Ready answer.",
            r#"{"intent":"question"}"#,
            "Draft answer.",
        ]));
        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let poller = ChatPoller::new(
            Arc::new(ForgejoClient::new(&server.uri(), "tok").unwrap()),
            Arc::new(Router::new().with(
                ar_llm::ModelTier::Cheap,
                Arc::<ScriptedProvider>::clone(&provider),
            )),
            Arc::new(InMemoryLearningsStore::new()),
            history,
            Arc::<RecordingDispatcher>::clone(&dispatcher),
            "auto-review",
            "auto-review",
        );
        poller.run_once_for_tests().await.unwrap();
        assert_eq!(poller.cursor_for(&pr_key).await, Some(11));
        for (stage, expected) in [(1, "Ready answer."), (2, "Draft answer.")] {
            phase.store(stage, Ordering::SeqCst);
            poller.run_once_for_tests().await.unwrap();
            poller.run_once_for_tests().await.unwrap();
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests.iter().any(|request| {
                    request.url.path() == comments_path
                        && request.body_json::<serde_json::Value>().is_ok_and(|body| {
                            body.get("body").and_then(serde_json::Value::as_str) == Some(expected)
                        })
                }),
                "expected the plain reply to receive {expected:?}"
            );
        }
        assert_eq!(poller.cursor_for(&pr_key).await, Some(15));
        assert_eq!(
            provider.call_count(),
            4,
            "only the two human replies in the owned review should reach chat"
        );
        assert!(dispatcher.seen.lock().unwrap().is_empty());
        server.verify().await;
    }

    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the repository spelling"
    )]
    fn plain_inline_reply(id: u64, body: &str, login: &str, is_bot: bool) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "body": body,
            "created_at": "2026-11-20T00:00:01Z",
            "user": {"login": login, "is_bot": is_bot},
            "path": "src/lib.rs",
            "position": 4_i32,
            "original_position": 0_i32
        })
    }

    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the repository spelling"
    )]
    async fn mount_plain_inline_replies(server: &MockServer, phase: &Arc<AtomicUsize>) {
        let pr_phase = Arc::clone(phase);
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(move |_: &MockRequest| {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": 1_i32,
                    "title": "Improve parsing",
                    "draft": pr_phase.load(Ordering::SeqCst) == 2,
                    "state": "open",
                    "head": {"ref": "topic", "sha": "deadbeef"},
                    "base": {"ref": "main", "sha": "cafef00d"}
                }))
            })
            .mount(server)
            .await;
        mount_reviews(
            server,
            "widgets",
            1,
            serde_json::json!([
                {"id": 1_i32, "state": "REQUEST_CHANGES", "user": {"login": "auto-review"}},
                {"id": 2_i32, "state": "COMMENT", "user": {"login": "bob"}},
                {"id": 3_i32, "state": "PENDING", "user": {"login": "bob"}}
            ]),
        )
        .await;
        let independent_review_phase = Arc::clone(phase);
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/repos/alice/widgets/pulls/1/reviews/2/comments",
            ))
            .respond_with(move |_: &MockRequest| {
                let mut comments = vec![plain_inline_reply(
                    11,
                    "An independent comment on the same line",
                    "bob",
                    false,
                )];
                if independent_review_phase.load(Ordering::SeqCst) == 2 {
                    comments.push(plain_inline_reply(
                        14,
                        "A reply to the independent review",
                        "bob",
                        false,
                    ));
                }
                ResponseTemplate::new(200).set_body_json(comments)
            })
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/repos/alice/widgets/pulls/1/reviews/3/comments",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(server)
            .await;
        let replies_phase = Arc::clone(phase);
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/repos/alice/widgets/pulls/1/reviews/1/comments",
            ))
            .respond_with(move |_: &MockRequest| {
                let reply_count = replies_phase.load(Ordering::SeqCst);
                let mut comments = vec![
                    plain_inline_reply(6, "An earlier reply in this discussion", "bob", false),
                    bot_finding(),
                ];
                for (id, body) in [
                    (12, "Would this fix the warning?"),
                    (13, "Is it fixed now?"),
                ]
                .into_iter()
                .take(reply_count)
                {
                    comments.push(plain_inline_reply(id, body, "bob", false));
                }
                if reply_count == 2 {
                    comments.push(plain_inline_reply(
                        15,
                        "Can you check again?",
                        "checks-bot",
                        true,
                    ));
                }
                ResponseTemplate::new(200).set_body_json(comments)
            })
            .mount(server)
            .await;
    }

    /// Run two poll cycles against a PR whose cursor is parked on the bot
    /// finding (10) and assert the inline `help` reply (12) is answered once.
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn assert_inline_help_reply_dispatches_once(server: MockServer) {
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cursors: SharedCommentCursors = Arc::new(Mutex::new(HashMap::from([(
            pr_key.clone(),
            CommentCursor::at(10),
        )])));
        let metrics = Arc::new(Metrics::new());
        let poller = hyphenated_identity_poller_for(&server, history, Arc::new(NoOpDispatcher))
            .with_cursors(cursors)
            .with_metrics(Arc::clone(&metrics));
        poller.run_once_for_tests().await.expect("first cycle");
        poller.run_once_for_tests().await.expect("second cycle");

        let out = metrics.render();
        assert!(
            out.contains("auto_review_poll_mentions_dispatched_total 1\n"),
            "{out}"
        );
        assert!(
            out.contains("auto_review_poll_pr_failures_total 0\n"),
            "{out}"
        );
        assert_eq!(poller.cursor_for(&pr_key).await, Some(12));
        server.verify().await;
    }

    #[tokio::test]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn inline_reply_in_a_later_review_dispatches_once_across_two_cycles() {
        let server = MockServer::start().await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([
                {"id": 1_i32, "state": "REQUEST_CHANGES", "user": {"login": "auto-review"}},
                {"id": 2_i32, "state": "COMMENT", "user": {"login": "bob"}}
            ]),
        )
        .await;
        mount_review_comments(&server, "widgets", 1, 1, serde_json::json!([bot_finding()])).await;
        mount_review_comments(&server, "widgets", 1, 2, serde_json::json!([help_reply()])).await;

        assert_inline_help_reply_dispatches_once(server).await;
    }

    #[tokio::test]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn inline_reply_attached_to_the_original_review_dispatches_once_across_two_cycles() {
        // Forgejo may attach a thread reply to the review that opened the
        // thread instead of creating a new review record; the poller must
        // not depend on either shape.
        let server = MockServer::start().await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([
                {"id": 1_i32, "state": "REQUEST_CHANGES", "user": {"login": "auto-review"}}
            ]),
        )
        .await;
        mount_review_comments(
            &server,
            "widgets",
            1,
            1,
            serde_json::json!([bot_finding(), help_reply()]),
        )
        .await;

        assert_inline_help_reply_dispatches_once(server).await;
    }

    #[tokio::test]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn reviews_reporting_no_inline_comments_are_not_listed() {
        // A review whose `comments_count` is 0 has no inline thread to reply
        // to, so listing its comments every cycle is pure load (THREAT-MODEL
        // T7). Reviews that omit the field are still listed.
        let server = MockServer::start().await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([
                {"id": 1_i32, "state": "REQUEST_CHANGES", "user": {"login": "auto-review"}},
                {"id": 2_i32, "state": "COMMENT", "user": {"login": "bob"}, "comments_count": 1_i32},
                {"id": 3_i32, "state": "COMMENT", "user": {"login": "mallory"}, "comments_count": 0_i32}
            ]),
        )
        .await;
        mount_review_comments(&server, "widgets", 1, 1, serde_json::json!([bot_finding()])).await;
        mount_review_comments(&server, "widgets", 1, 2, serde_json::json!([help_reply()])).await;
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/repos/alice/widgets/pulls/1/reviews/3/comments",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;

        assert_inline_help_reply_dispatches_once(server).await;
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn first_sight_seeds_cursor_past_historical_inline_replies_without_dispatching() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 3_i32, "body": "looks good", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([{"id": 1_i32, "state": "COMMENT", "user": {"login": "bob"}}]),
        )
        .await;
        mount_review_comments(
            &server,
            "widgets",
            1,
            1,
            serde_json::json!([{
                "id": 15_i32,
                "body": "@auto_review re-review",
                "user": {"login": "bob"},
                "path": "src/lib.rs",
                "position": 4_i32,
                "original_position": 0_i32
            }]),
        )
        .await;
        // Mount the re-review side effects so a broken first-sight guard
        // would reach the dispatcher instead of failing on a 404.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 1_i32,
                "title": "x",
                "body": "",
                "draft": false,
                "head": {"ref": "t", "sha": "newsha"},
                "base": {"ref": "main", "sha": "ms"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .mount(&server)
            .await;

        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let poller = poller_for(
            &server,
            history,
            Arc::<RecordingDispatcher>::clone(&dispatcher),
        );
        poller.run_once_for_tests().await.expect("ok");

        assert_eq!(poller.cursor_for(&pr_key).await, Some(15));
        assert!(
            dispatcher.seen.lock().unwrap().is_empty(),
            "first sight must not dispatch historical inline mentions"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn inline_comments_authored_by_the_bot_are_skipped() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        // First poll seeds with no reviews; second sees the bot's own
        // inline finding, which mentions the bot.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/pulls/1/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([{"id": 1_i32, "state": "COMMENT", "user": {"login": "auto_review"}}]),
        )
        .await;
        mount_review_comments(
            &server,
            "widgets",
            1,
            1,
            serde_json::json!([{
                "id": 11_i32,
                "body": "Reply `@auto_review re-review` after fixing this.",
                "user": {"login": "auto_review"},
                "path": "src/lib.rs",
                "position": 4_i32,
                "original_position": 0_i32
            }]),
        )
        .await;

        let dispatcher = Arc::new(RecordingDispatcher {
            seen: StdMutex::new(Vec::new()),
        });
        let dispatcher_dyn: Arc<dyn JobDispatcher> = Arc::<RecordingDispatcher>::clone(&dispatcher);
        let poller = poller_for(&server, history, dispatcher_dyn);
        poller.run_once_for_tests().await.expect("seed");
        poller.run_once_for_tests().await.expect("ok");

        assert_eq!(poller.cursor_for(&pr_key).await, Some(11));
        assert!(dispatcher.seen.lock().unwrap().is_empty());
        let posts = server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 0, "the bot must never reply to its own finding");
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn older_inline_reply_is_not_lost_behind_a_newer_top_level_comment() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        // Top-level comment 20 is listed before inline reply 12 is, but
        // both are new; the shared cursor must not skip 12.
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 20_i32, "body": "@auto-review help", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([{"id": 1_i32, "state": "COMMENT", "user": {"login": "auto-review"}}]),
        )
        .await;
        mount_review_comments(
            &server,
            "widgets",
            1,
            1,
            serde_json::json!([bot_finding(), help_reply()]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .expect(2)
            .mount(&server)
            .await;

        let cursors: SharedCommentCursors = Arc::new(Mutex::new(HashMap::from([(
            pr_key.clone(),
            CommentCursor::at(10),
        )])));
        let poller = hyphenated_identity_poller_for(&server, history, Arc::new(NoOpDispatcher))
            .with_cursors(cursors);
        poller.run_once_for_tests().await.expect("ok");

        assert_eq!(poller.cursor_for(&pr_key).await, Some(20));
        server.verify().await;
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn webhook_claiming_a_newer_top_level_mention_does_not_drop_an_older_inline_reply() {
        // Inline reply 12 lands, then within the same poll interval a
        // top-level mention 20 arrives and the issue_comment webhook claims
        // it before the poller runs. The poller must still answer 12, must
        // not answer 20 a second time, and must not repeat either later.
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let pr_key = key("alice", "widgets", 1);
        history.record(&pr_key, "deadbeef").await.unwrap();

        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 20_i32, "body": "@auto-review help", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;
        mount_reviews(
            &server,
            "widgets",
            1,
            serde_json::json!([{"id": 1_i32, "state": "COMMENT", "user": {"login": "auto-review"}}]),
        )
        .await;
        mount_review_comments(
            &server,
            "widgets",
            1,
            1,
            serde_json::json!([bot_finding(), help_reply()]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/alice/widgets/issues/1/comments"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99_i32})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cursors: SharedCommentCursors = Arc::new(Mutex::new(HashMap::from([(
            pr_key.clone(),
            CommentCursor::at(10),
        )])));
        assert!(
            claim_chat_comment(&cursors, pr_key.clone(), 20).await,
            "the webhook claims the newer top-level mention first"
        );
        let metrics = Arc::new(Metrics::new());
        let poller = hyphenated_identity_poller_for(&server, history, Arc::new(NoOpDispatcher))
            .with_cursors(cursors)
            .with_metrics(Arc::clone(&metrics));
        poller.run_once_for_tests().await.expect("first cycle");
        poller.run_once_for_tests().await.expect("second cycle");

        let out = metrics.render();
        assert!(
            out.contains("auto_review_poll_mentions_dispatched_total 1\n"),
            "{out}"
        );
        assert_eq!(poller.cursor_for(&pr_key).await, Some(20));
        server.verify().await;
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "The poll step and its in-memory fixtures must succeed before checking the result"
    )]
    #[expect(
        clippy::separated_literal_suffix,
        reason = "Typed comment fixtures use the spelling required by unseparated_literal_suffix"
    )]
    async fn review_listing_errors_fail_only_that_pr() {
        let server = MockServer::start().await;
        let history = Arc::new(InMemoryReviewHistory::new());
        let k_reviews_down = key("alice", "broken", 1);
        let k_comments_down = key("alice", "gadgets", 3);
        let k_good = key("alice", "widgets", 2);
        history.record(&k_reviews_down, "x").await.unwrap();
        history.record(&k_comments_down, "z").await.unwrap();
        history.record(&k_good, "y").await.unwrap();

        for (repo, pr) in [("broken", 1_i32), ("gadgets", 3_i32)] {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/api/v1/repos/alice/{repo}/issues/{pr}/comments"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/broken/pulls/1/reviews"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        mount_reviews(
            &server,
            "gadgets",
            3,
            serde_json::json!([{"id": 4_i32, "state": "COMMENT", "user": {"login": "bob"}}]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/repos/alice/gadgets/pulls/3/reviews/4/comments",
            ))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/alice/widgets/issues/2/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 3_i32, "body": "no mention", "user": {"login": "carol"}}
            ])))
            .mount(&server)
            .await;
        mount_reviews(&server, "widgets", 2, serde_json::json!([])).await;

        let metrics = Arc::new(Metrics::new());
        let poller = poller_for(&server, history, Arc::new(NoOpDispatcher))
            .with_metrics(Arc::clone(&metrics));
        poller.run_once_for_tests().await.expect("ok");

        let out = metrics.render();
        assert!(
            out.contains("auto_review_poll_pr_failures_total 2\n"),
            "{out}"
        );
        assert_eq!(poller.cursor_for(&k_good).await, Some(3));
        assert_eq!(poller.cursor_for(&k_reviews_down).await, None);
        assert_eq!(poller.cursor_for(&k_comments_down).await, None);
        assert!(matches!(
            poller.poll_pr(&k_reviews_down).await,
            Err(PollerError::Forgejo(_))
        ));
    }
}
