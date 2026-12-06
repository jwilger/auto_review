//! Strict GitHub thread inventory, separate from best-effort REST review context.

use crate::{host_error, Client, Error, MAX_LIST_PAGES, STATUS_REQUEST_TIMEOUT};
use ar_forge::{HostError, OwnedReviewThread, ReviewThreadAnchor, ReviewThreadRevision};
use core::time::Duration;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio::time::timeout;

/// Thread inventory and follow-up comment pagination operations.
const THREAD_QUERIES: &str = "
    query ReviewThreads($owner: String!, $repo: String!, $number: Int!, $after: String) {
        repository(owner: $owner, name: $repo) {
            pullRequest(number: $number) {
                baseRefOid headRefOid state
                reviewThreads(first: 100, after: $after) {
                    nodes {
                        id isResolved isOutdated path line diffSide
                        comments(first: 1) {
                            ...CommentPage
                            nodes { originalCommit { oid } originalLine path }
                        }
                    }
                    pageInfo { hasNextPage endCursor }
                    totalCount
                }
            }
        }
    }
    query ThreadComments($id: ID!, $after: String!) {
        node(id: $id) {
            ... on PullRequestReviewThread {
                id isResolved comments(first: 100, after: $after) { ...CommentPage }
            }
        }
    }
    fragment CommentPage on PullRequestReviewCommentConnection {
        nodes { id body author { __typename ... on Bot { databaseId } } replyTo { id } }
        pageInfo { hasNextPage endCursor }
        totalCount
    }
";

/// Mutation returning both the target thread ID and its resolution state.
const RESOLVE_THREAD: &str = "
    mutation ResolveThread($id: ID!) {
        resolveReviewThread(input: { threadId: $id }) { thread { id isResolved } }
    }
";

/// Both current and legacy review rendering begin blocking findings with this
/// severity label. Consult it only after proving the root belongs to the App.
const ERROR_PREFIX: &str = "\u{1f534} **Error:** ";

/// REST representation of the App's bot user.
#[derive(Deserialize)]
struct BotAccount {
    /// Numeric user account ID, distinct from the App ID.
    id: u64,
    /// REST account type; must be Bot.
    #[serde(rename = "type")]
    kind: String,
    /// Canonical account login.
    login: String,
}

/// GraphQL review comment and its relationship to the thread root.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    /// Actor who posted the comment, if still visible.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    author: Option<CommentAuthor>,
    /// Comment body as published on GitHub.
    body: String,
    /// Opaque GraphQL comment ID.
    id: String,
    /// Commit associated with the comment at creation.
    original_commit: Option<CommentCommit>,
    /// File line at creation, not the current line or a diff offset.
    original_line: Option<u32>,
    /// File path returned for the root comment.
    path: Option<String>,
    /// Parent comment when this is a reply.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    reply_to: Option<NodeId>,
}

impl Comment {
    /// Use only matching root coordinates on the head side. GitHub supplies
    /// the side on the thread, but no historical comparison base for LEFT.
    fn historical_anchor(&self, path: &str, side: Option<&str>) -> Option<ReviewThreadAnchor> {
        if side != Some("RIGHT") || self.path.as_deref() != Some(path) {
            return None;
        }
        let oid = &self.original_commit.as_ref()?.oid;
        if oid.len() != 40 || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let line = self.original_line.filter(|line| *line > 0)?;
        Some(ReviewThreadAnchor::new_side(oid.clone(), line))
    }
}

/// GraphQL original commit referenced by a root comment.
#[derive(Deserialize)]
struct CommentCommit {
    /// Full original commit object ID returned by GitHub.
    oid: String,
}

/// GraphQL actor identity used to distinguish bots from other authors.
#[derive(Deserialize)]
struct CommentAuthor {
    /// Numeric user account ID, requested only for bots.
    #[serde(rename = "databaseId")]
    database_id: Option<u64>,
    /// GraphQL actor type.
    #[serde(rename = "__typename")]
    kind: String,
}

/// Complete page of a GraphQL connection; null nodes are rejected.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    /// Non-null rows on this page.
    nodes: Vec<T>,
    /// Cursor and continuation status.
    page_info: PageInfo,
    /// Reported number of rows across all pages.
    total_count: usize,
}

/// GraphQL response envelope; errors invalidate even usable-looking data.
#[derive(Deserialize)]
struct GraphQlResponse {
    /// Leave data untyped until GraphQL errors have been checked.
    data: Option<Box<RawValue>>,
    /// Reported GraphQL errors, if any.
    #[serde(default)]
    errors: Vec<Value>,
}

/// GraphQL node reference.
#[derive(Deserialize)]
struct NodeId {
    /// Opaque GraphQL node ID.
    id: String,
}

/// Pagination information paired with each connection page.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    /// Cursor at which to resume if another page exists.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    end_cursor: Option<String>,
    /// Whether GitHub reports another page.
    has_next_page: bool,
}

/// Track consistency across pages; a cap or stalled cursor is an error, not EOF.
#[derive(Default)]
struct Pagination {
    /// Previously followed cursors.
    cursors: HashSet<String>,
    /// Number of rows consumed so far.
    seen: usize,
    /// Expected count from the first page.
    total: Option<usize>,
}

impl Pagination {
    /// Validate one page and return the next cursor, or confirmed EOF.
    fn advance<T>(&mut self, page: &Connection<T>) -> Result<Option<String>, HostError> {
        if *self.total.get_or_insert(page.total_count) != page.total_count {
            return Err(incomplete("connection total changed while paging"));
        }
        self.seen = self.seen.saturating_add(page.nodes.len());
        if self.seen > page.total_count
            || page.page_info.has_next_page != (self.seen < page.total_count)
        {
            return Err(incomplete("connection nodes do not match its total"));
        }
        if page.nodes.is_empty() && page.total_count != 0 {
            return Err(incomplete("empty page in a nonempty connection"));
        }
        if !page.page_info.has_next_page {
            return Ok(None);
        }
        let cursor = page
            .page_info
            .end_cursor
            .as_ref()
            .filter(|cursor| !cursor.is_empty() && self.cursors.insert((*cursor).clone()))
            .ok_or_else(|| incomplete("missing or repeated pagination cursor"))?;
        if self.cursors.len() >= usize::try_from(MAX_LIST_PAGES).unwrap_or(usize::MAX) {
            return Err(incomplete("pagination limit reached"));
        }
        Ok(Some(cursor.clone()))
    }
}

/// GraphQL result for the repository-scoped thread inventory query.
#[derive(Deserialize)]
struct RepositoryData {
    /// Repository representing the requested owner/name.
    repository: RepositoryPullRequest,
}

/// PR located within the requested repository.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryPullRequest {
    /// PR scoped to that repository.
    pull_request: PullRequestThreadInventory,
}

/// GraphQL result of the thread resolution mutation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveData {
    /// Mutation payload, required even on HTTP success.
    resolve_review_thread: ResolvePayload,
}

/// Thread state returned by the resolution mutation.
#[derive(Deserialize)]
struct ResolvePayload {
    /// Server's description of the thread after the write.
    thread: ThreadState,
}

/// Thread row including the first page of comments.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThread {
    /// Initial page, requested with a single root comment.
    comments: Connection<Comment>,
    /// Side in the current diff.
    diff_side: Option<String>,
    /// Whether the anchor is outdated.
    is_outdated: Option<bool>,
    /// Current line, absent when GitHub cannot locate it.
    line: Option<u32>,
    /// Repository path referenced by this thread.
    path: String,
    /// Thread identity and resolution state.
    #[serde(flatten)]
    state: ThreadState,
}

impl ReviewThread {
    /// Never use an outdated or original line to suppress a current finding.
    fn anchor(&self, head: Option<&str>, base: Option<&str>) -> Option<ReviewThreadAnchor> {
        let head_sha = head.filter(|sha| !sha.is_empty())?;
        let line = self.line.filter(|line| *line > 0)?;
        if self.is_outdated != Some(false) {
            return None;
        }
        match self.diff_side.as_deref()? {
            "RIGHT" => Some(ReviewThreadAnchor::new_side(head_sha.to_owned(), line)),
            "LEFT" => Some(ReviewThreadAnchor::old_side(
                head_sha.to_owned(),
                base.filter(|sha| !sha.is_empty())?.to_owned(),
                line,
            )),
            _ => None,
        }
    }
}

/// PR fields returned by the thread inventory query.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestThreadInventory {
    /// Current base revision.
    base_ref_oid: Option<String>,
    /// Current head revision.
    head_ref_oid: Option<String>,
    /// Connection scoped to the requested PR.
    review_threads: Connection<ReviewThread>,
    /// GitHub's PR state (OPEN, CLOSED or MERGED).
    state: String,
}

/// Follow-up page of comments, with thread state for validation.
#[derive(Deserialize)]
struct ThreadComments {
    /// Additional comments beyond the initial root.
    comments: Connection<Comment>,
    /// Thread identity and resolution state at the time of this page.
    #[serde(flatten)]
    state: ThreadState,
}

/// GraphQL result for direct thread lookup.
#[derive(Deserialize)]
struct ThreadCommentsData {
    /// Thread returned for the requested node ID.
    node: ThreadComments,
}

/// Opaque thread identity and native resolution state.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadState {
    /// Opaque GraphQL thread ID, not a comment ID.
    id: String,
    /// Native GitHub thread resolution flag.
    is_resolved: bool,
}

/// Strict thread requests backed by an authenticated GitHub client.
#[expect(clippy::pub_with_shorthand, reason = "rustfmt shortens pub(in super)")]
pub(super) struct ThreadClient<'client> {
    /// Client bound to the API base and App credentials.
    client: &'client Client,
}

impl<'client> ThreadClient<'client> {
    /// Bind the authenticated App's slug to the distinct numeric bot user ID.
    async fn authenticated_bot_id(&self, token: &str, limit: Duration) -> Result<u64, HostError> {
        timeout(limit, async {
            let app = self
                .client
                .get_authenticated_app()
                .await
                .map_err(|error| host_error(&error))?;
            if app.id == 0
                || app.slug.is_empty()
                || !app
                    .slug
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(HostError::new("GitHub App identity is invalid"));
            }
            let url = self
                .client
                .url(&format!("users/{}%5Bbot%5D", app.slug))
                .map_err(|error| host_error(&error))?;
            let bot: BotAccount = self
                .client
                .get_with_installation_token(url, token)
                .await
                .map_err(|error| host_error(&error))?;
            if bot.id == 0 || bot.kind != "Bot" || !bot.login.eq_ignore_ascii_case(&app.bot_login())
            {
                return Err(HostError::new(
                    "GitHub App bot account could not be confirmed",
                ));
            }
            Ok(bot.id)
        })
        .await
        .unwrap_or_else(|_| Err(host_error(&Error::Timeout(limit))))
    }

    /// Make an installation-authenticated GraphQL request and reject partial data.
    async fn graphql<T>(
        &self,
        query: &str,
        operation: &str,
        variables: Value,
        token: &str,
    ) -> Result<T, HostError>
    where
        T: for<'de> Deserialize<'de>,
    {
        // GitHub Enterprise Server serves GraphQL at /api/graphql, not /api/v3/graphql.
        let route = if self.client.base.path().ends_with("/api/v3/") {
            "../graphql"
        } else {
            "graphql"
        };
        let url = self.client.url(route).map_err(|error| host_error(&error))?;
        let body = json!({"query": query, "operationName": operation, "variables": variables});
        let response: GraphQlResponse = timeout(
            STATUS_REQUEST_TIMEOUT,
            self.client.post_with_installation_token(url, &body, token),
        )
        .await
        .unwrap_or(Err(Error::Timeout(STATUS_REQUEST_TIMEOUT)))
        .map_err(|error| graphql_transport_error(operation, &error))?;
        if !response.errors.is_empty() {
            // Do not log arbitrary server messages or partial data.
            let forbidden = response
                .errors
                .iter()
                .any(|error| error.get("type").and_then(Value::as_str) == Some("FORBIDDEN"));
            return Err(if operation == "ResolveThread" && forbidden {
                HostError::new(
                    "GitHub GraphQL ResolveThread returned FORBIDDEN; check that the App \
                     installation has accepted Contents: write and Pull requests: write",
                )
            } else {
                HostError::new(format!("GitHub GraphQL {operation} returned errors"))
            });
        }
        let data = response.data.ok_or_else(|| {
            HostError::new(format!("GitHub GraphQL {operation} returned no data"))
        })?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the decode error can include raw response data"
        )]
        let decoded = serde_json::from_str(data.get()).map_err(|_| {
            HostError::new(format!(
                "GitHub GraphQL {operation} returned malformed data"
            ))
        });
        decoded
    }

    /// Use the existing GitHub transport and App credentials.
    pub(super) const fn new(client: &'client Client) -> Self {
        Self { client }
    }

    /// Prove root ownership and exhaust replies for any unresolved owned blocker.
    async fn owned_blocker(
        &self,
        thread: ReviewThread,
        anchor: Option<ReviewThreadAnchor>,
        bot_id: u64,
        token: &str,
    ) -> Result<Option<OwnedReviewThread>, HostError> {
        let mut pagination = Pagination::default();
        let mut page = thread.comments;
        let mut next = pagination.advance(&page)?;
        let mut comments = page.nodes.into_iter();
        let root = comments
            .next()
            .filter(|root| root.reply_to.is_none() && !root.id.is_empty())
            .ok_or_else(|| incomplete("missing review thread root"))?;
        let author = root
            .author
            .as_ref()
            .ok_or_else(|| incomplete("missing root author"))?;
        if author.kind.is_empty() {
            return Err(incomplete("missing root author type"));
        }
        if author.kind != "Bot" {
            return Ok(None);
        }
        let author_id = author
            .database_id
            .filter(|id| *id > 0)
            .ok_or_else(|| incomplete("missing bot root account ID"))?;
        if author_id != bot_id || !root.body.starts_with(ERROR_PREFIX) {
            return Ok(None);
        }
        if thread.path.is_empty() {
            return Err(incomplete("missing blocking thread path"));
        }
        let historical_anchor = root.historical_anchor(&thread.path, thread.diff_side.as_deref());
        let mut ids = HashSet::from([root.id]);
        let mut replies = Vec::new();
        loop {
            for reply in comments {
                if reply.id.is_empty()
                    || !reply
                        .reply_to
                        .is_some_and(|parent| ids.contains(&parent.id))
                    || !ids.insert(reply.id)
                {
                    return Err(incomplete("missing, repeated, or unbound thread reply"));
                }
                replies.push(reply.body);
            }
            let Some(after) = next else { break };
            let data: ThreadCommentsData = self
                .graphql(
                    THREAD_QUERIES,
                    "ThreadComments",
                    json!({"id": thread.state.id, "after": after}),
                    token,
                )
                .await?;
            if data.node.state.id != thread.state.id || data.node.state.is_resolved {
                return Err(incomplete("thread changed while fetching replies"));
            }
            page = data.node.comments;
            next = pagination.advance(&page)?;
            comments = page.nodes.into_iter();
        }
        let mut owned = OwnedReviewThread::new(thread.state.id, thread.path, root.body, replies);
        owned.anchor = anchor;
        owned.historical_anchor = historical_anchor;
        Ok(Some(owned))
    }

    /// Read a complete inventory of unresolved blockers owned by the App.
    pub(super) async fn owned_review_threads(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        token: &str,
        identity_limit: Duration,
    ) -> Result<Vec<OwnedReviewThread>, HostError> {
        let bot_id = self.authenticated_bot_id(token, identity_limit).await?;
        let mut after = None::<String>;
        let mut pagination = Pagination::default();
        let mut ids = HashSet::new();
        let mut revision = None;
        let mut blockers = Vec::new();
        loop {
            let data: RepositoryData = self
                .graphql(
                    THREAD_QUERIES,
                    "ReviewThreads",
                    json!({"owner": owner, "repo": repo, "number": number, "after": after}),
                    token,
                )
                .await?;
            let PullRequestThreadInventory {
                base_ref_oid,
                head_ref_oid,
                review_threads: page,
                state,
            } = data.repository.pull_request;
            let (Some(base), Some(head)) = (base_ref_oid.as_ref(), head_ref_oid.as_ref()) else {
                return Err(incomplete("missing PR revisions"));
            };
            if base.is_empty() || head.is_empty() || state != "OPEN" {
                return Err(incomplete("PR is not open with known revisions"));
            }
            let page_revision = ReviewThreadRevision::new(base.clone(), head.clone());
            if revision.get_or_insert_with(|| page_revision.clone()) != &page_revision {
                return Err(incomplete("PR revision changed while paging"));
            }
            after = pagination.advance(&page)?;
            for thread in page.nodes {
                if thread.state.id.is_empty() || !ids.insert(thread.state.id.clone()) {
                    return Err(incomplete("missing or repeated thread ID"));
                }
                if thread.state.is_resolved {
                    continue;
                }
                let anchor = thread.anchor(head_ref_oid.as_deref(), base_ref_oid.as_deref());
                if let Some(mut blocker) = self.owned_blocker(thread, anchor, bot_id, token).await?
                {
                    blocker.revision = Some(page_revision.clone());
                    blockers.push(blocker);
                }
            }
            if after.is_none() {
                return Ok(blockers);
            }
        }
    }

    /// Recheck the assessed thread with the review token before using the resolution token.
    #[expect(
        clippy::too_many_arguments,
        reason = "keep the PR identity, evidence and two distinct token scopes explicit"
    )]
    pub(super) async fn resolve_owned_review_thread(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        thread: &OwnedReviewThread,
        review_token: &str,
        resolution_token: &str,
        identity_limit: Duration,
    ) -> Result<(), HostError> {
        // IDs supplied by the caller are not authorization. Re-inventory the
        // specified PR and require the exact finding and replies assessed.
        let current = self
            .owned_review_threads(owner, repo, number, review_token, identity_limit)
            .await?;
        if !current.contains(thread) {
            return Err(HostError::new(
                "GitHub blocking thread is no longer confirmed as owned and unchanged",
            ));
        }
        let data: ResolveData = self
            .graphql(
                RESOLVE_THREAD,
                "ResolveThread",
                json!({"id": thread.id}),
                resolution_token,
            )
            .await?;
        let confirmed = data.resolve_review_thread.thread;
        if confirmed.id != thread.id || !confirmed.is_resolved {
            return Err(HostError::new(
                "GitHub did not confirm resolution of the requested review thread",
            ));
        }
        Ok(())
    }
}

/// Report the GraphQL transport failure without exposing a raw response body.
#[expect(
    clippy::rest_pattern_accessible_field,
    reason = "never read the response body when reporting GraphQL transport failures"
)]
fn graphql_transport_error(operation: &str, error: &Error) -> HostError {
    let detail = if let &Error::Api { status, .. } = error {
        format!("HTTP {status}")
    } else if matches!(error, &Error::Json(_)) {
        "malformed JSON response".to_owned()
    } else {
        error.to_string()
    };
    HostError::new(format!("GitHub GraphQL {operation}: {detail}"))
}

/// Describe why a complete, trustworthy inventory could not be established.
fn incomplete(reason: &str) -> HostError {
    HostError::new(format!(
        "incomplete GitHub review thread inventory: {reason}"
    ))
}
