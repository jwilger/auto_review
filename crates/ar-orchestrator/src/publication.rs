//! Pin PR mutations made by the review pipeline to the admitted snapshot.
use ar_forge::{
    ChangedFile, CreateReviewRequest, CreatedReview, HostError, OwnedReviewThread, PrReviewComment,
    PullRequestSummary, PullReviewSummary, ReviewHost,
};
use ar_forgejo::CommitStatus;
use async_trait::async_trait;
use core::sync::atomic::{AtomicBool, Ordering};

/// Read-before-write guard. The forge can still change the PR between the
/// check and the write; the process-local PR queue only serializes our jobs.
pub struct PublicationHost<'snapshot> {
    /// Forge client that owns the actual reads and writes.
    host: &'snapshot dyn ReviewHost,
    /// PR state used to compute the verdict.
    snapshot: &'snapshot PullRequestSummary,
    /// Once an edit is observed, no subsequent write may succeed.
    superseded: AtomicBool,
}

impl<'snapshot> PublicationHost<'snapshot> {
    /// Check that the forge still reports the reviewed snapshot.
    pub async fn check(&self, owner: &str, repo: &str, pr_number: u64) -> Result<(), HostError> {
        if self.was_superseded() {
            return Err(HostError::new("pull request changed during review"));
        }
        let live = self.host.get_pull_request(owner, repo, pr_number).await?;
        let expected = self.snapshot;
        if same_admission_state(expected, &live)
            && live
                .author_login
                .eq_ignore_ascii_case(&expected.author_login)
            && live.title == expected.title
            && live.body == expected.body
        {
            Ok(())
        } else {
            self.superseded.store(true, Ordering::Relaxed);
            Err(HostError::new("pull request changed during review"))
        }
    }

    /// Start guarding writes against the snapshot admitted by the dispatcher.
    pub fn new(host: &'snapshot dyn ReviewHost, snapshot: &'snapshot PullRequestSummary) -> Self {
        Self {
            host,
            snapshot,
            superseded: AtomicBool::new(false),
        }
    }

    /// Whether an earlier write guard detected an edit.
    pub fn was_superseded(&self) -> bool {
        self.superseded.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ReviewHost for PublicationHost<'_> {
    async fn bot_login(&self) -> Result<String, HostError> {
        self.host.bot_login().await
    }

    async fn create_review(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        request: &CreateReviewRequest,
    ) -> Result<CreatedReview, HostError> {
        self.check(owner, repo, pr_number).await?;
        self.host
            .create_review(owner, repo, pr_number, request)
            .await
    }

    async fn dismiss_review(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        review_id: u64,
        message: &str,
    ) -> Result<(), HostError> {
        self.check(owner, repo, pr_number).await?;
        self.host
            .dismiss_review(owner, repo, pr_number, review_id, message)
            .await
    }

    async fn file_list_may_be_capped(&self, count: usize) -> bool {
        self.host.file_list_may_be_capped(count).await
    }

    async fn get_compare_diff(
        &self,
        owner: &str,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<String, HostError> {
        self.host.get_compare_diff(owner, repo, base, head).await
    }

    async fn get_pr_diff(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<String, HostError> {
        self.host.get_pr_diff(owner, repo, pr_number).await
    }

    async fn get_pull_request(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<PullRequestSummary, HostError> {
        self.host.get_pull_request(owner, repo, pr_number).await
    }

    async fn list_changed_files(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<ChangedFile>, HostError> {
        self.host.list_changed_files(owner, repo, pr_number).await
    }

    async fn list_inline_review_comments(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<ar_forge::InlineReviewComment>, HostError> {
        self.host
            .list_inline_review_comments(owner, repo, pr_number)
            .await
    }

    async fn list_pr_review_comments(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrReviewComment>, HostError> {
        self.host
            .list_pr_review_comments(owner, repo, pr_number)
            .await
    }

    async fn list_pull_review_comments(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        review_id: u64,
    ) -> Result<Vec<PrReviewComment>, HostError> {
        self.host
            .list_pull_review_comments(owner, repo, pr_number, review_id)
            .await
    }

    async fn list_pull_reviews(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PullReviewSummary>, HostError> {
        self.host.list_pull_reviews(owner, repo, pr_number).await
    }

    async fn list_pull_reviews_for_update(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PullReviewSummary>, HostError> {
        self.host
            .list_pull_reviews_for_update(owner, repo, pr_number)
            .await
    }

    async fn post_commit_status(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), HostError> {
        self.host.post_commit_status(owner, repo, sha, status).await
    }

    async fn resolve_owned_review_thread(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        thread: &OwnedReviewThread,
    ) -> Result<(), HostError> {
        self.check(owner, repo, pr_number).await?;
        self.host
            .resolve_owned_review_thread(owner, repo, pr_number, thread)
            .await
    }

    async fn unresolved_owned_review_threads(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<OwnedReviewThread>, HostError> {
        self.host
            .unresolved_owned_review_threads(owner, repo, pr_number)
            .await
    }

    async fn update_pull_request(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<(), HostError> {
        self.check(owner, repo, pr_number).await?;
        self.host
            .update_pull_request(owner, repo, pr_number, title, body)
            .await
    }
}

/// PR attributes that must not drift between successful admission and review.
pub fn same_admission_state(expected: &PullRequestSummary, live: &PullRequestSummary) -> bool {
    live.head.sha == expected.head.sha
        && live.head.ref_name == expected.head.ref_name
        && live.base.sha == expected.base.sha
        && live.base.ref_name == expected.base.ref_name
        && live.state == expected.state
        && live.draft == expected.draft
}
