//! Strict Forgejo REST inventory for approval decisions, not best-effort chat context.

use super::{decode_json_response, host_error, Client, PAGINATION_MAX_PAGES, PAGINATION_PAGE_SIZE};
use alloc::collections::BTreeMap;
use ar_forge::{HostError, OwnedReviewThread, ReviewHost as _, ReviewThreadAnchor};
use core::time::Duration;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use std::collections::HashSet;

/// Bound each strict inventory or resolution request independently.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Separate independent blocking comments in a portable finding. Ordinary
/// A review and the expected size of its complete comment snapshot.
#[derive(Deserialize)]
struct ReviewRow {
    /// Number of inline code comments reported by Forgejo, including zero.
    comments_count: usize,
    /// Head revision on which the review was posted.
    commit_id: Option<String>,
    /// Review identifier in the pull request.
    id: u64,
}

/// Numeric account identity; a login is not ownership evidence.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
struct UserId {
    /// Forgejo accounts have positive IDs; ghost accounts may use a negative ID.
    id: i64,
}

/// Distinguish an absent API field from an explicit unresolved state.
#[derive(Clone, Copy, Default)]
enum Resolver {
    /// The response did not establish a resolution state.
    #[default]
    Missing,
    /// The API returned an explicit null.
    Open,
    /// The API returned an account as resolver.
    Resolved(UserId),
}

/// Inline comment fields needed to reconstruct and verify a conversation.
#[derive(Deserialize)]
struct CommentRow {
    /// Original Markdown.
    body: String,
    /// Commit to which Forgejo attributed this comment's stored line.
    commit_id: Option<String>,
    /// Creation time normalized before root selection.
    #[serde(deserialize_with = "read_timestamp")]
    created_at: i64,
    /// REST comment identifier.
    id: u64,
    /// Old-side line, or zero for a new-side comment.
    original_position: i64,
    /// Persisted tree path.
    path: String,
    /// New-side line, or zero for an old-side comment.
    position: i64,
    /// Review holding this comment.
    pull_request_review_id: u64,
    /// Explicit state on the root, when supported.
    #[serde(default, deserialize_with = "read_resolver")]
    resolver: Resolver,
    /// Comment author.
    user: UserId,
}

impl CommentRow {
    /// Only bot-authored blocking findings may be reconciled.
    fn is_owned_blocker(&self, actor: i64) -> bool {
        self.user.id == actor
            // Covers both the historical label and the current `(blocking)` form.
            && self.body.starts_with("\u{1f534} **Error:** ")
    }

    /// Treat only explicit null or a valid resolver as evidence of state.
    fn is_resolved(&self) -> Result<bool, HostError> {
        match self.resolver {
            Resolver::Open => Ok(false),
            Resolver::Resolved(user) if user.id > 0 => Ok(true),
            Resolver::Missing | Resolver::Resolved(_) => Err(HostError::new(
                "Forgejo did not establish the review root's resolution state",
            )),
        }
    }

    /// A persisted new-side line is usable only if it was not blamed to another commit.
    fn owned_anchor(&self, review_head: Option<&str>) -> Option<ReviewThreadAnchor> {
        let head = review_head.filter(|sha| !sha.is_empty())?;
        let line = u32::try_from(self.position).ok().filter(|line| *line > 0)?;
        (self.original_position == 0 && self.commit_id.as_deref() == Some(head))
            .then(|| ReviewThreadAnchor::new_side(head.to_owned(), line))
    }

    /// Verify the returned comment still denotes the exact preflight root.
    fn same_root(&self, other: &Self) -> bool {
        self.id == other.id
            && self.pull_request_review_id == other.pull_request_review_id
            && self.user == other.user
            && self.body == other.body
            && self.path == other.path
            && self.position == other.position
            && self.original_position == other.original_position
            && self.created_at == other.created_at
    }

    /// Reconstruct Forgejo's positive new-side or negative old-side line.
    fn signed_line(&self) -> Result<i64, HostError> {
        match (self.position, self.original_position) {
            (line, 0) if line > 0 => Ok(line),
            (0, line) if line > 0 => Ok(line.saturating_neg()),
            _ => Err(HostError::new("invalid Forgejo review comment line")),
        }
    }
}

/// Unresolved bot conversation reconstructed from the REST snapshots.
struct Thread {
    /// Exactly the snapshot supplied to the reviewer for assessment.
    owned: OwnedReviewThread,
    /// Earliest comment at the anchor, retained verbatim for native resolution.
    root: CommentRow,
}

/// Require native resolution capability and authenticate ownership by ID.
async fn checked_actor(client: &Client) -> Result<i64, HostError> {
    if !client.capabilities().await.resolve_threads {
        // ADR-0026's edit-original fallback is presentation only. It cannot
        // supply native resolution evidence to this contract.
        return Err(HostError::new(
            "Forgejo native review thread resolution is not available",
        ));
    }
    client
        .authenticated_user()
        .await
        .map_err(|error| host_error(&error))?
        .id
        .and_then(|id| i64::try_from(id).ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| HostError::new("Forgejo token account has no valid numeric ID"))
}

/// Read a bounded, complete review listing or fail without partial results.
async fn strict_reviews(client: &Client, pull: &str) -> Result<Vec<ReviewRow>, HostError> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut total = None;
    let incomplete = || HostError::new("incomplete Forgejo review pagination");
    for page in 1..=PAGINATION_MAX_PAGES {
        let url = client
            .url(&format!(
                "{pull}/reviews?page={page}&limit={PAGINATION_PAGE_SIZE}"
            ))
            .map_err(|error| host_error(&error))?;
        let response = client
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| host_error(&error.into()))?;
        if let Some(header) = response.headers().get("x-total-count") {
            let count = header
                .to_str()
                .ok()
                .and_then(|text| text.parse::<usize>().ok())
                .ok_or_else(incomplete)?;
            if *total.get_or_insert(count) != count {
                return Err(incomplete());
            }
        }
        let rows: Vec<ReviewRow> = decode_json_response(response)
            .await
            .map_err(|error| host_error(&error))?;
        if total.is_some_and(|count| all.len().saturating_add(rows.len()) > count) {
            return Err(incomplete());
        }
        if rows.is_empty() {
            return if total.is_none_or(|count| all.len() == count) {
                Ok(all)
            } else {
                Err(incomplete())
            };
        }
        for row in rows {
            if row.id == 0 || !seen.insert(row.id) {
                return Err(incomplete());
            }
            all.push(row);
        }
        if total == Some(all.len()) {
            return Ok(all);
        }
        // Without a reported count, a short page is not necessarily the last:
        // Forgejo can clamp `limit` to an instance-specific maximum.
    }
    Err(incomplete())
}

/// Fetch and validate each review's whole comment snapshot.
async fn unresolved(client: &Client, pull: &str, actor: i64) -> Result<Vec<Thread>, HostError> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for review in strict_reviews(client, pull).await? {
        let url = client
            .url(&format!("{pull}/reviews/{}/comments", review.id))
            .map_err(|error| host_error(&error))?;
        // This endpoint returns the whole review without pagination.
        let response = client
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| host_error(&error.into()))?;
        let comments: Vec<CommentRow> = decode_json_response(response)
            .await
            .map_err(|error| host_error(&error))?;
        if comments.len() != review.comments_count {
            return Err(HostError::new(
                "incomplete Forgejo per-review comment snapshot",
            ));
        }
        collect_owned_roots(&review, comments, actor, &mut seen, &mut result)?;
    }
    Ok(result)
}

/// Rebuild Forgejo's signed-line conversations and retain only open bot roots.
fn collect_owned_roots(
    review: &ReviewRow,
    comments: Vec<CommentRow>,
    actor: i64,
    seen: &mut HashSet<u64>,
    result: &mut Vec<Thread>,
) -> Result<(), HostError> {
    let mut groups = BTreeMap::<_, Vec<CommentRow>>::new();
    for comment in comments {
        if comment.pull_request_review_id != review.id
            || comment.id == 0
            || comment.user.id == 0
            || comment.path.is_empty()
            || !seen.insert(comment.id)
        {
            return Err(HostError::new(
                "invalid Forgejo per-review comment snapshot",
            ));
        }
        groups
            .entry((comment.path.clone(), comment.signed_line()?))
            .or_default()
            .push(comment);
    }
    // Review ID and PR are already fixed by the enclosing request. This is
    // Forgejo's persisted conversation key, not an anchor in the latest diff.
    for mut group in groups.into_values() {
        group.sort_unstable_by_key(|comment| (comment.created_at, comment.id));
        let mut ordered = group.into_iter();
        let Some(root) = ordered.next() else {
            continue;
        };
        if root.is_owned_blocker(actor) && !root.is_resolved()? {
            // Forgejo uses the same native thread for independent inline
            // findings posted at this anchor. Resolving its root clears them all.
            let review_head = review.commit_id.as_deref();
            let mut anchor = root.owned_anchor(review_head);
            let mut blockers = Vec::new();
            let mut replies = Vec::new();
            for comment in ordered {
                if matches!(comment.resolver, Resolver::Resolved(_)) {
                    return Err(HostError::new(
                        "Forgejo reported resolution on a non-root reply",
                    ));
                }
                if comment.is_owned_blocker(actor) {
                    // The portable anchor must be valid for every grouped blocker.
                    anchor = anchor.filter(|_| comment.commit_id.as_deref() == review_head);
                    if comment.body != root.body && !blockers.contains(&comment.body) {
                        blockers.push(comment.body);
                    }
                } else {
                    replies.push(comment.body);
                }
            }
            let mut owned = OwnedReviewThread::new(
                root.id.to_string(),
                root.path.clone(),
                root.body.clone(),
                replies,
            );
            owned.additional_findings = blockers;
            owned.historical_anchor.clone_from(&anchor);
            owned.anchor = anchor;
            result.push(Thread { owned, root });
        }
    }
    Ok(())
}

/// Inventory unresolved blocking threads owned by the token account.
#[expect(
    clippy::pub_with_shorthand,
    reason = "shared only with the parent client"
)]
pub(super) async fn inventory(
    client: &Client,
    owner: &str,
    repo: &str,
    pr: u64,
) -> Result<Vec<OwnedReviewThread>, HostError> {
    let actor = checked_actor(client).await?;
    let pull = format!("repos/{owner}/{repo}/pulls/{pr}");
    Ok(unresolved(client, &pull, actor)
        .await?
        .into_iter()
        .map(|thread| thread.owned)
        .collect())
}

/// Resolve only an unchanged bot root and verify the returned state.
#[expect(
    clippy::pub_with_shorthand,
    reason = "shared only with the parent client"
)]
pub(super) async fn resolve(
    client: &Client,
    owner: &str,
    repo: &str,
    pr: u64,
    thread: &OwnedReviewThread,
) -> Result<(), HostError> {
    let actor = checked_actor(client).await?;
    let pull = format!("repos/{owner}/{repo}/pulls/{pr}");
    let current = unresolved(client, &pull, actor)
        .await?
        .into_iter()
        .find(|candidate| candidate.owned == *thread)
        .ok_or_else(|| {
            HostError::new("Forgejo review thread is not the same unresolved bot-owned root")
        })?;
    let url = client
        .url(&format!(
            "repos/{owner}/{repo}/pulls/comments/{}/resolve",
            current.root.id
        ))
        .map_err(|error| host_error(&error))?;
    let response = client
        .http
        .post(url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|error| host_error(&error.into()))?;
    let root: CommentRow = decode_json_response(response)
        .await
        .map_err(|error| host_error(&error))?;
    if !root.same_root(&current.root) || !root.is_resolved()? {
        return Err(HostError::new(
            "Forgejo did not confirm resolution of the expected review root",
        ));
    }
    Ok(())
}

/// Decode a present resolver; serde handles an absent field separately.
fn read_resolver<'de, Input>(input: Input) -> Result<Resolver, Input::Error>
where
    Input: Deserializer<'de>,
{
    Ok(Option::<UserId>::deserialize(input)?.map_or(Resolver::Open, Resolver::Resolved))
}

/// Decode Forgejo creation time for chronological root selection.
fn read_timestamp<'de, Input>(input: Input) -> Result<i64, Input::Error>
where
    Input: Deserializer<'de>,
{
    let value = String::deserialize(input)?;
    forgejo_seconds(value.as_bytes())
        .ok_or_else(|| Input::Error::custom("invalid Forgejo comment timestamp"))
}

/// Forgejo serializes its integer Unix seconds as RFC3339 (no fractional
/// seconds), potentially with a non-UTC offset. Root selection must agree
/// with the server's chronological order, including across a change of offset.
#[expect(
    clippy::arithmetic_side_effects,
    clippy::integer_division,
    clippy::integer_division_remainder_used,
    clippy::ref_patterns,
    reason = "fixed-width date components bound all arithmetic; calendar division truncates deliberately and the trailing slice is borrowed"
)]
#[expect(
    clippy::pub_with_shorthand,
    reason = "shared only with the parent client"
)]
pub(super) fn forgejo_seconds(value: &[u8]) -> Option<i64> {
    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, b'T', h1, h2, b':', n1, n2, b':', s1, s2, ref offset @ ..] =
        *value
    else {
        return None;
    };
    let year = digits([y1, y2, y3, y4])?;
    let month = digits([m1, m2])?;
    let day = digits([d1, d2])?;
    let hour = digits([h1, h2])?;
    let minute = digits([n1, n2])?;
    let second = digits([s1, s2])?;
    if year == 0 || day == 0 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let index = usize::try_from(month.checked_sub(1)?).ok()?;
    if day > *months.get(index)? {
        return None;
    }
    let past = year - 1;
    let days = 365 * past + past / 4 - past / 100
        + past / 400
        + months.get(..index)?.iter().sum::<i64>()
        + day;
    let local = days * 86_400 + hour * 3_600 + minute * 60 + second;
    match *offset {
        [b'Z'] => Some(local),
        [sign @ (b'+' | b'-'), oh1, oh2, b':', om1, om2] => {
            let hours = digits([oh1, oh2])?;
            let minutes = digits([om1, om2])?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = hours * 3_600 + minutes * 60;
            Some(if sign == b'+' {
                local - seconds
            } else {
                local + seconds
            })
        }
        _ => None,
    }
}

/// Parse fixed-width ASCII decimal date components.
#[expect(
    clippy::arithmetic_side_effects,
    reason = "inputs have at most four digits"
)]
fn digits<const N: usize>(bytes: [u8; N]) -> Option<i64> {
    bytes.into_iter().try_fold(0, |value, digit| {
        digit
            .is_ascii_digit()
            .then(|| value * 10 + i64::from(digit - b'0'))
    })
}
