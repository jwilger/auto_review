//! Map validated review output to a repository-host review request.

use crate::approval::{recommend, ApprovalInputs, ApprovalPolicy, MergeRecommendation};
use crate::diff::{anchor_text, char_boundary_prefix};
use crate::fingerprint::{finding_id, fp_anchor, fp_text, occurrence_id};
use crate::outstanding::FAILED_METADATA;
use crate::scope::posted_range;
use crate::threads::{stamp_comparison, ThreadStatus};
use ar_forge::{CreateReviewRequest, ReviewComment, ReviewEvent};
use ar_prompts::{FindingCategory, FindingSide, ReviewFinding, ReviewOutput, ReviewSeverity};
use core::fmt::Write as _;
use std::path::Path;

/// Cap on the rendered review body posted to Forgejo. Forgejo
/// accepts large review bodies but a multi-MB markdown blob from
/// a misbehaving LLM (no length cap on the schema's `summary` /
/// `walkthrough` / `mermaid` fields) would either 422 the
/// `create_review` POST or render unreadably. Cap at 32 KiB to
/// fit comfortably under any practical Forgejo limit while
/// holding any reasonable summary + walkthrough + mermaid block.
const REVIEW_BODY_MAX_BYTES: usize = 32 * 1024;

/// Leave room in the rendered body for the verdict and findings.
const WITHHELD_PATH_NOTICE_MAX_BYTES: usize = 4_096;

/// Cap on the `message` text inlined into each review comment's
/// body. The review JSON schema enforces minLength=1 but no max,
/// so a misbehaving LLM could emit multi-KB-per-finding messages.
/// With many findings × huge messages, the `create_review` payload
/// would either 422 (size limit) or render an unreadable wall of
/// text. 4 KiB per message comfortably holds any actionable
/// reviewer comment.
const FINDING_MESSAGE_MAX_BYTES: usize = 4_096;

/// Cap on the rendered finding title. The schema asks for 8 words or
/// fewer but does not bound the length, so the model's title is not
/// trusted to stay short.
const FINDING_TITLE_MAX_BYTES: usize = 120;

/// Presentation suffix, not part of the concern's identity.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) const UNCERTAINTY_FOOTER: &str = "\n\nThis possible blocker was not independently verified. Reply with evidence that the PR does not introduce or worsen the problem, or explain what prevents it.";

/// Coordinates shared by all inline comments in a review.
#[non_exhaustive]
pub struct Posting<'review> {
    /// Local comparison provenance, when available.
    pub comparison: Option<&'review str>,
    /// Reviewed patch, never the incremental walkthrough.
    pub diff: &'review str,
    /// Reviewed commit.
    pub head_sha: &'review str,
    /// Advertise reply commands.
    pub hint: bool,
    /// Repository name including its owner.
    pub owner_repo: &'review str,
    /// Pull request number.
    pub pr: u64,
    /// Host namespace.
    pub provider: &'review str,
    /// Fallback source for anchors outside the patch.
    pub workspace: Option<&'review Path>,
}

impl<'review> Posting<'review> {
    /// Supply the coordinates and full PR patch for a standalone review.
    #[inline]
    #[must_use = "the context must be supplied to the mapper"]
    pub const fn new(
        provider: &'review str,
        owner_repo: &'review str,
        pr: u64,
        head_sha: &'review str,
        diff: &'review str,
    ) -> Self {
        Self {
            provider,
            owner_repo,
            pr,
            head_sha,
            diff,
            hint: true,
            comparison: None,
            workspace: None,
        }
    }
}

/// One inline finding in the order submitted to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PostedFinding {
    /// Model classification.
    pub category: ar_prompts::FindingCategory,
    /// Host comment identifier when readback matched this finding.
    pub comment_id: Option<u64>,
    /// Versioned code fingerprint.
    pub fp_anchor: String,
    /// Versioned description fingerprint.
    pub fp_text: String,
    /// PR-head-specific identity.
    pub id: String,
    /// Last line when the model supplied a range.
    pub line_end: Option<u32>,
    /// First line.
    pub line_start: u32,
    /// First 280 Unicode characters of the original message.
    pub message_excerpt: String,
    /// Repository-relative path.
    pub path: String,
    /// Posted severity.
    pub severity: ReviewSeverity,
    /// Original title, possibly blank.
    pub title: String,
}

/// Keep the body findings separate until approval text fixes the available space.
#[derive(Default)]
pub struct MappedFindings {
    /// Inline comments do not share the review body budget.
    posted: Vec<PostedFinding>,
    /// Escaped body sections, with offsets relative to their start.
    sections: String,
    /// Byte position of the first character of each finding's content.
    starts: Vec<(usize, ReviewSeverity, FindingCategory)>,
}

/// Totals cover inline and body findings. Only inline comments carry reply metadata.
#[derive(Default)]
#[non_exhaustive]
pub struct PublishedFindings {
    pub category_counts: [usize; FindingCategory::ALL.len()],
    pub errors: usize,
    pub notes: usize,
    pub posted: Vec<PostedFinding>,
    pub warnings: usize,
}

impl PublishedFindings {
    /// Tally each submitted finding in both dimensions.
    fn count(&mut self, severity: ReviewSeverity, category: FindingCategory) {
        let total = match severity {
            ReviewSeverity::Error => &mut self.errors,
            ReviewSeverity::Warning => &mut self.warnings,
            ReviewSeverity::Note => &mut self.notes,
        };
        *total = total.saturating_add(1);
        for (label, count) in FindingCategory::ALL
            .into_iter()
            .zip(&mut self.category_counts)
        {
            if label == category {
                *count = count.saturating_add(1);
                break;
            }
        }
    }
}

/// Append trusted metadata only after capping and escaping model output.
fn stamp(
    comment: &mut ReviewComment,
    finding: &ReviewFinding,
    posting: &Posting<'_>,
    prior: &[PostedFinding],
) -> PostedFinding {
    if let Some(base) = posting.comparison {
        stamp_comparison(comment, base);
    }
    let code = anchor_text(posting.diff, posting.workspace, finding);
    let anchor = fp_anchor(&finding.path, finding.category.as_str(), &code);
    let description = if finding.title.trim().is_empty() {
        &finding.message
    } else {
        &finding.title
    };
    let text = fp_text(&finding.path, description);
    let canonical = finding_id(
        posting.provider,
        posting.owner_repo,
        posting.pr,
        posting.head_sha,
        &anchor,
        &text,
    );
    // Repeat occurrences keep the same stable fingerprints. Only the
    // reference within this review needs disambiguation.
    let occurrence = prior
        .iter()
        .filter(|entry| entry.fp_anchor == anchor && entry.fp_text == text)
        .count();
    let id = occurrence_id(canonical, occurrence);
    if posting.hint {
        comment.body.push_str(&feedback_hint(&id));
    }
    let marker = format!("\n\n<!-- auto-review:finding v1 id={id} a={anchor} t={text} -->");
    comment.body.push_str(&marker);
    let (line_start, line_end) = posted_range(posting.diff, finding);
    PostedFinding {
        category: finding.category,
        comment_id: None,
        fp_anchor: anchor,
        fp_text: text,
        id,
        line_end,
        line_start,
        message_excerpt: finding.message.chars().take(280).collect(),
        path: finding.path.clone(),
        severity: finding.severity,
        title: finding.title.clone(),
    }
}

/// Human-readable reference preceding a v1 marker.
fn feedback_hint(id: &str) -> String {
    format!("\n\n<sub>ar:{id:.8} \u{b7} reply @auto-review addressed | wontfix | incorrect</sub>")
}

/// Strip only a complete trailing v1 marker and its matching optional hint.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn strip_marker(body: &str) -> &str {
    let Some((content, suffix)) = body.rsplit_once("\n\n<!-- auto-review:finding v1 id=") else {
        return body;
    };
    let Some((id, rest)) = suffix.split_once(" a=") else {
        return body;
    };
    let Some((anchor, text)) = rest
        .strip_suffix(" -->")
        .and_then(|fields| fields.split_once(" t="))
    else {
        return body;
    };
    if id.len() == 32
        && anchor.len() == 12
        && text.len() == 12
        && [id, anchor, text]
            .iter()
            .all(|value| value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return content.strip_suffix(&feedback_hint(id)).unwrap_or(content);
    }
    body
}

/// Map a validated [`ReviewOutput`] to a Forgejo [`CreateReviewRequest`].
///
/// Conventions:
/// - The review body starts with the verdict and counts derived from the
///   findings actually posted. Optional walkthrough and Mermaid follow.
/// - `event` is `RequestChanges` if any finding has severity `Error`,
///   otherwise `Comment`. Advisory findings are printed in the review body
///   and never open conversations that require resolution.
/// - Each unique blocking finding with a line anchor becomes one inline
///   `ReviewComment`; file-level blockers instead appear in the review body.
///   Multi-line ranges are rendered as a `**Lines N–M:**` prefix in the
///   comment since Forgejo's per-line position schema doesn't carry an end line.
#[inline]
#[must_use = "mapping has no side effects; the request must be posted to take effect"]
pub fn output_to_review_request(out: &ReviewOutput, posting: &Posting<'_>) -> CreateReviewRequest {
    map_review(out, posting, false)
}

/// Map final findings and the trusted metadata check into one posted verdict.
#[inline]
#[must_use = "the resulting verdict and comments must be posted to take effect"]
pub fn map_review(
    out: &ReviewOutput,
    posting: &Posting<'_>,
    metadata_blocks: bool,
) -> CreateReviewRequest {
    let (mut request, _, findings) = map_review_with_evidence(
        out,
        posting,
        metadata_blocks,
        &[],
        &ThreadStatus::default(),
        Vec::new(),
        ("", ApprovalInputs::default(), &ApprovalPolicy::default()),
    );
    request.body = render_body(out, &request.body, findings).0;
    request
}

/// Render unverified blockers with a request for clarifying evidence.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn map_review_with_evidence(
    out: &ReviewOutput,
    posting: &Posting<'_>,
    metadata_blocks: bool,
    uncertain: &[ReviewFinding],
    threads: &ThreadStatus,
    withheld_paths: Vec<String>,
    context: (&str, ApprovalInputs<'_>, &ApprovalPolicy),
) -> (CreateReviewRequest, MergeRecommendation, MappedFindings) {
    let mut posted = Vec::new();
    let mut seen_findings = Vec::new();
    let mut file_blockers = Vec::new();
    let mut suggestions = Vec::new();
    let mut comments = Vec::new();
    for finding in &out.findings {
        let anchor = (finding.severity == ReviewSeverity::Error && finding.line_start > 0)
            .then_some((finding.path.as_str(), finding.side, finding.line_start));
        let key = (finding.severity, finding.message.as_str(), anchor);
        if seen_findings.contains(&key) {
            continue;
        }
        seen_findings.push(key);
        if finding.severity != ReviewSeverity::Error {
            suggestions.push(finding);
        } else if finding.line_start == 0 {
            file_blockers.push(finding);
        } else {
            let mut comment = finding_to_comment(finding);
            if uncertain.contains(finding) {
                comment.body.push_str(UNCERTAINTY_FOOTER);
            }
            posted.push(stamp(&mut comment, finding, posting, &posted));
            comments.push(comment);
        }
    }
    let blockers = comments.len().saturating_add(file_blockers.len());
    let event = if blockers > 0 || metadata_blocks || threads.blocks() {
        ReviewEvent::RequestChanges
    } else {
        ReviewEvent::Comment
    };
    let verdict = if event == ReviewEvent::RequestChanges {
        "Changes requested"
    } else {
        "Comment"
    };
    let advisory = suggestions.len();
    let metadata = if metadata_blocks { FAILED_METADATA } else { "" };
    let mut summary = format!(
        "**{verdict}** \u{2014} Blocking findings: {blockers}. Non-blocking findings: {advisory}.{metadata}"
    );
    let (config_advisory, mut inputs, policy) = context;
    inputs.errors = blockers;
    inputs.warnings = suggestions
        .iter()
        .filter(|finding| finding.severity == ReviewSeverity::Warning)
        .count();
    inputs.notes = advisory.saturating_sub(inputs.warnings);
    if metadata_blocks {
        inputs.flags.push("PR metadata requires changes");
    }
    if threads.blocks() {
        inputs.flags.push("review threads require attention");
    }
    summary.push_str("\n\nMerge recommendation: ");
    let recommendation = recommend(&inputs, policy);
    summary.push_str(&recommendation.to_string());
    summary.push_str(config_advisory);
    threads.append_reasons(&mut summary);
    append_withheld_paths(&mut summary, withheld_paths);
    let mut findings = MappedFindings {
        posted,
        ..MappedFindings::default()
    };
    append_summary_findings(
        &mut findings,
        "File-level blockers",
        file_blockers,
        uncertain,
    );
    append_summary_findings(&mut findings, "Non-blocking suggestions", suggestions, &[]);

    (
        CreateReviewRequest {
            body: summary,
            commit_id: posting.head_sha.to_owned(),
            event,
            comments,
        },
        recommendation,
        findings,
    )
}

/// Render findings that must not open an inline conversation.
fn append_summary_findings(
    mapped: &mut MappedFindings,
    heading: &str,
    findings: Vec<&ReviewFinding>,
    uncertain: &[ReviewFinding],
) {
    let summary = &mut mapped.sections;
    if findings.is_empty() || write!(summary, "\n\n## {heading}\n").is_err() {
        return;
    }
    for finding in findings {
        if summary.len() >= REVIEW_BODY_MAX_BYTES {
            break;
        }
        let path = sanitize_title(&finding.path).replace("<!--", r"<\!--");
        let line = finding.line_start;
        let location = if line == 0 {
            path
        } else {
            format!("{path}:{line}")
        };
        let body = finding_body(finding).replace("<!--", r"<\!--");
        let evidence = if uncertain.contains(finding) {
            " (Not independently verified.)"
        } else {
            ""
        };
        if write!(summary, "\n- {location} \u{2014} ").is_err() {
            break;
        }
        mapped
            .starts
            .push((summary.len(), finding.severity, finding.category));
        if writeln!(summary, "{body}{evidence}").is_err() {
            break;
        }
    }
}

/// Render the top-level review body: summary, walkthrough and Mermaid
/// sections, capped at [`REVIEW_BODY_MAX_BYTES`].
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn render_body(
    out: &ReviewOutput,
    preamble: &str,
    mapped: MappedFindings,
) -> (String, PublishedFindings) {
    const TRUNCATION_NOTE: &str = "\n\n[review body truncated]\n";
    let mut body = preamble.replace("<!--", r"<\!--");
    let start = body.len();
    body.push_str(&mapped.sections);
    if !out.walkthrough.is_empty() {
        body.push_str("\n\n## Walkthrough\n\n");
        body.push_str(&out.walkthrough.replace("<!--", r"<\!--"));
    }
    if !out.mermaid.is_empty() {
        body.push_str("\n\n```mermaid\n");
        body.push_str(&out.mermaid.trim().replace("<!--", r"<\!--"));
        body.push_str("\n```");
    }
    let visible = if body.len() > REVIEW_BODY_MAX_BYTES {
        let prefix_budget = REVIEW_BODY_MAX_BYTES.saturating_sub(TRUNCATION_NOTE.len());
        let prefix_bytes = char_boundary_prefix(&body, prefix_budget).len();
        body.truncate(prefix_bytes);
        body.push_str(TRUNCATION_NOTE);
        prefix_bytes
    } else {
        body.len()
    };
    let mut counts = PublishedFindings::default();
    for finding in &mapped.posted {
        counts.count(finding.severity, finding.category);
    }
    for (offset, severity, category) in mapped.starts {
        if start.saturating_add(offset) < visible {
            counts.count(severity, category);
        }
    }
    counts.posted = mapped.posted;
    (body, counts)
}

/// Add a bounded notice before model Markdown so a fenced block cannot hide it.
fn append_withheld_paths(body: &mut String, mut paths: Vec<String>) {
    const OMITTED_PATHS: &str = "\n[additional credential-like paths omitted]\n";
    if paths.is_empty() {
        return;
    }
    paths.sort_unstable();
    paths.dedup();
    let mut notice = String::from("\n\nAuto-review withheld contents for the credential-like paths below. Please confirm that no secrets are committed.\n\n");
    for path in paths {
        let line = format!("    {}\n", path.escape_debug());
        let line_capacity = WITHHELD_PATH_NOTICE_MAX_BYTES
            .saturating_sub(notice.len())
            .saturating_sub(OMITTED_PATHS.len());
        if line.len() > line_capacity {
            notice.push_str(OMITTED_PATHS);
            break;
        }
        notice.push_str(&line);
    }
    body.push_str(&notice);
}

/// Render one finding as an inline review comment on its first line.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn finding_to_comment(finding: &ReviewFinding) -> ReviewComment {
    ReviewComment {
        path: finding.path.clone(),
        body: finding_body(finding).replace("<!--", r"<\!--"),
        old_position: (finding.side == FindingSide::Old).then_some(finding.line_start),
        new_position: (finding.side != FindingSide::Old).then_some(finding.line_start),
    }
}

/// Render the content shared by inline and summary findings.
fn finding_body(finding: &ReviewFinding) -> String {
    let escaped = finding.message.replace("<!--", r"<\!--");
    let message = if escaped.len() > FINDING_MESSAGE_MAX_BYTES {
        format!(
            "{}… [truncated]",
            char_boundary_prefix(&escaped, FINDING_MESSAGE_MAX_BYTES)
        )
    } else {
        escaped
    };
    let label = severity_label(finding.severity);
    let title = sanitize_title(&finding.title);
    let disposition = if finding.severity == ReviewSeverity::Error {
        "blocking"
    } else {
        "non-blocking"
    };
    let prefix = if title.is_empty() {
        format!("{label} ({disposition})")
    } else {
        format!("{label} ({disposition}) **{title}** —")
    };
    match finding.line_end {
        Some(end) if finding.line_start > 0 && end > finding.line_start => {
            format!(
                "{prefix} **Lines {}–{}:** {message}",
                finding.line_start, end
            )
        }
        _ => format!("{prefix} {message}"),
    }
}

/// Make a model-supplied title safe to inline after the severity label:
/// trim it, collapse every run of whitespace or control characters
/// (newlines included) to a single space so it stays on one line, and cap
/// it at [`FINDING_TITLE_MAX_BYTES`] on a char boundary with `…` appended
/// when cut.
#[expect(
    clippy::non_ascii_literal,
    reason = "the ellipsis is the exact character appended to cut titles in posted comments; \
              a \\u{2026} escape would hide what reviewers see"
)]
fn sanitize_title(raw: &str) -> String {
    let mut collapsed =
        String::with_capacity(raw.len().min(FINDING_TITLE_MAX_BYTES.saturating_add(4)));
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !collapsed.is_empty();
        } else {
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(ch);
        }
    }
    if collapsed.len() <= FINDING_TITLE_MAX_BYTES {
        return collapsed;
    }
    // Leave room for the ellipsis so the rendered title stays within the cap.
    let budget = FINDING_TITLE_MAX_BYTES.saturating_sub('…'.len_utf8());
    let mut truncated = char_boundary_prefix(&collapsed, budget)
        .trim_end()
        .to_owned();
    truncated.push('…');
    truncated
}

/// Label that opens each inline comment, by severity.
#[expect(
    clippy::non_ascii_literal,
    reason = "the emoji are the exact severity markers posted in review comments; escapes \
              would hide what reviewers see"
)]
fn severity_label(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::Error => "🔴 **Error:**",
        ReviewSeverity::Warning => "🟡 **Warning:**",
        ReviewSeverity::Note => "💡 **Note:**",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn request_for_head(out: &ReviewOutput, head: &str) -> CreateReviewRequest {
        output_to_review_request(out, &Posting::new("forgejo", "org/repo", 1, head, ""))
    }

    #[test]
    fn deletion_anchor_uses_preimage_including_context() {
        let patch = "diff --git a/src/x.rs b/src/x.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n context\n";
        let mut removed = finding(ReviewSeverity::Error, 1, Some(2));
        removed.side = FindingSide::Old;
        assert_eq!(anchor_text(patch, None, &removed), "old\ncontext");
    }

    #[test]
    fn moved_anchor_uses_context_and_limits_the_range_to_three_lines() {
        let patch = "diff --git a/src/x.rs b/src/x.rs\n@@ -1,4 +1,4 @@\n-old\n+ first\n second\n third\n fourth\n";
        let code = anchor_text(patch, None, &finding(ReviewSeverity::Error, 1, Some(4)));
        assert_eq!(code, "first\nsecond\nthird");
        let moved = patch.replace("+1,4", "+21,4");
        assert_eq!(
            anchor_text(&moved, None, &finding(ReviewSeverity::Error, 21, Some(24))),
            code
        );
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "fixture setup errors must fail the test"
    )]
    fn missing_context_uses_checkout() {
        let root = tempfile::tempdir().expect("temporary checkout");
        fs::create_dir_all(root.path().join("src")).expect("source directory");
        fs::write(
            root.path().join("src/x.rs"),
            "before\n  start\nend  \nafter",
        )
        .expect("write source");
        let patch = "diff --git a/src/x.rs b/src/x.rs\n@@ -1,0 +2 @@\n+  start\n";
        assert_eq!(
            anchor_text(
                patch,
                Some(root.path()),
                &finding(ReviewSeverity::Error, 2, Some(3))
            ),
            "start\nend"
        );
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "missing expected findings must fail the test"
    )]
    fn posted_matches_unique_inline_comments_even_without_hints() {
        let mut blocker = finding(ReviewSeverity::Error, 2, Some(3));
        blocker.message = "\u{2600}".repeat(300);
        let out = output(
            "",
            vec![
                blocker.clone(),
                blocker,
                finding(ReviewSeverity::Warning, 1, None),
                finding(ReviewSeverity::Error, 0, None),
            ],
        );
        let posting = Posting {
            comparison: None,
            diff: "",
            head_sha: "abc",
            hint: false,
            owner_repo: "o/r",
            pr: 7,
            provider: "github",
            workspace: None,
        };
        let (req, _, findings) = map_review_with_evidence(
            &out,
            &posting,
            false,
            &[],
            &ThreadStatus::default(),
            Vec::new(),
            ("", ApprovalInputs::default(), &ApprovalPolicy::default()),
        );
        let posted = findings.posted;
        assert_eq!(posted.len(), 1);
        let entry = posted.first().expect("posted finding");
        assert_eq!(req.comments.len(), 1);
        let comment = req.comments.first().expect("inline comment");
        assert_eq!(entry.message_excerpt, "\u{2600}".repeat(280));
        assert_eq!(
            entry.id,
            finding_id("github", "o/r", 7, "abc", &entry.fp_anchor, &entry.fp_text)
        );
        assert!(comment.body.contains(&entry.id));
        assert!(!comment.body.contains("<sub>"));
        assert_eq!(
            strip_marker(&comment.body),
            finding_to_comment(out.findings.first().expect("blocker")).body
        );
    }

    fn output(summary: &str, findings: Vec<ReviewFinding>) -> ReviewOutput {
        ReviewOutput {
            summary: summary.into(),
            walkthrough: String::new(),
            mermaid: String::new(),
            findings,
        }
    }

    fn finding(severity: ReviewSeverity, line_start: u32, line_end: Option<u32>) -> ReviewFinding {
        ReviewFinding {
            path: "src/x.rs".into(),
            line_start,
            side: FindingSide::New,
            line_end,
            severity,
            message: "do the thing".into(),
            title: String::new(),
            category: ar_prompts::FindingCategory::Correctness,
        }
    }

    fn titled(mut finding: ReviewFinding, title: &str) -> ReviewFinding {
        finding.title = title.into();
        finding
    }

    #[test]
    #[expect(
        clippy::non_ascii_literal,
        reason = "the fixture and expected text hold the exact non-ASCII characters (em dash, ellipsis, emoji, multi-byte letters) the code under test renders or must cut on a character boundary; escapes would edit what the test checks"
    )]
    fn titled_single_line_finding_renders_bold_title_after_severity() {
        let req = request_for_head(
            &output(
                "",
                vec![titled(
                    finding(ReviewSeverity::Warning, 4, None),
                    "Unchecked index",
                )],
            ),
            "x",
        );
        assert!(req
            .body
            .contains("🟡 **Warning:** (non-blocking) **Unchecked index** — do the thing"));
    }

    #[test]
    #[expect(
        clippy::non_ascii_literal,
        reason = "the fixture and expected text hold the exact non-ASCII characters (em dash, ellipsis, emoji, multi-byte letters) the code under test renders or must cut on a character boundary; escapes would edit what the test checks"
    )]
    fn titled_multi_line_finding_renders_title_before_line_range() {
        let req = request_for_head(
            &output(
                "",
                vec![titled(
                    finding(ReviewSeverity::Warning, 5, Some(9)),
                    "Unchecked index",
                )],
            ),
            "x",
        );
        assert!(req.body.contains(
            "🟡 **Warning:** (non-blocking) **Unchecked index** — **Lines 5–9:** do the thing"
        ));
    }

    #[test]
    fn whitespace_only_title_renders_exactly_as_untitled() {
        for (start, end) in [(4, None), (5, Some(9))] {
            let untitled = request_for_head(
                &output("", vec![finding(ReviewSeverity::Note, start, end)]),
                "x",
            );
            let blank = request_for_head(
                &output(
                    "",
                    vec![titled(finding(ReviewSeverity::Note, start, end), " \t\n ")],
                ),
                "x",
            );
            assert_eq!(blank.body, untitled.body);
        }
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "a failed setup, fixture or tool call should fail this test at that line with the labelled message"
    )]
    #[expect(
        clippy::non_ascii_literal,
        reason = "the fixture and expected text hold the exact non-ASCII characters (em dash, ellipsis, emoji, multi-byte letters) the code under test renders or must cut on a character boundary; escapes would edit what the test checks"
    )]
    fn multi_line_and_overlong_title_renders_on_one_line_within_cap() {
        let raw = format!("Unchecked\n\n index\r\t{}", "y".repeat(500));
        let req = request_for_head(
            &output(
                "",
                vec![titled(finding(ReviewSeverity::Warning, 4, None), &raw)],
            ),
            "x",
        );
        let body = req
            .body
            .lines()
            .find(|line| line.contains("Warning:"))
            .expect("suggestion line");
        assert!(!body.contains('\r') && !body.contains('\t'));
        let title = body
            .split_once("🟡 **Warning:** (non-blocking) **")
            .map(|(_, text)| text)
            .and_then(|rest| rest.split_once("** — "))
            .map(|(title, _)| title)
            .expect("title segment");
        assert!(
            title.starts_with("Unchecked index y"),
            "title was {title:?}"
        );
        assert!(title.ends_with('…'));
        assert!(
            title.len() <= FINDING_TITLE_MAX_BYTES,
            "len {}",
            title.len()
        );
        assert!(body.ends_with("do the thing"));
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings are read by this test's assertions; renaming them would edit those assertions"
    )]
    fn category_does_not_affect_review_event() {
        use ar_prompts::FindingCategory;
        for severity in [
            ReviewSeverity::Note,
            ReviewSeverity::Warning,
            ReviewSeverity::Error,
        ] {
            let events: Vec<ReviewEvent> = FindingCategory::ALL
                .iter()
                .map(|category| {
                    let mut finding = finding(severity, 1, None);
                    finding.category = *category;
                    request_for_head(&output("", vec![finding]), "x").event
                })
                .collect();
            assert!(
                events.iter().all(|e| *e == events[0]),
                "{severity:?} gave differing events {events:?}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::assert_is_empty,
        reason = "the emptiness assertion stays as written; this lint-only change leaves assertions unedited"
    )]
    fn clean_output_defaults_to_comment() {
        let req = request_for_head(&output("lgtm", vec![]), "deadbeef");
        assert_eq!(req.event, ReviewEvent::Comment);
        assert!(req.comments.is_empty());
        assert_eq!(
            req.body,
            "**Comment** \u{2014} Blocking findings: 0. Non-blocking findings: 0.\n\nMerge recommendation: Needs human review \u{2014} author or bot identity unavailable"
        );
        assert_eq!(req.commit_id, "deadbeef");
    }

    #[test]
    fn any_error_severity_promotes_to_request_changes() {
        let req = request_for_head(
            &output(
                "issues",
                vec![
                    finding(ReviewSeverity::Note, 1, None),
                    finding(ReviewSeverity::Error, 2, None),
                ],
            ),
            "x",
        );
        assert_eq!(req.event, ReviewEvent::RequestChanges);
        assert!(req
            .body
            .contains("Merge recommendation: Changes requested \u{2014} blocking findings"));
    }

    #[test]
    fn advisory_only_output_is_approved_without_inline_threads() {
        for severity in [ReviewSeverity::Warning, ReviewSeverity::Note] {
            let req = request_for_head(&output("minor", vec![finding(severity, 7, None)]), "x");
            assert_eq!(req.event, ReviewEvent::Comment);
            assert_eq!(req.comments.len(), 0);
            assert!(req.body.contains("Non-blocking suggestions"));
            assert!(req.body.contains("src/x.rs:7"));
            assert!(req.body.contains("do the thing"));
        }
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    fn line_start_becomes_new_position() {
        let req = request_for_head(
            &output("", vec![finding(ReviewSeverity::Error, 17, None)]),
            "x",
        );
        assert_eq!(req.comments[0].new_position, Some(17));
        assert!(req.comments[0].old_position.is_none());
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(clippy::single_char_pattern, reason = "the assertion stays as written")]
    fn multi_line_range_is_annotated_in_body() {
        let req = request_for_head(
            &output("", vec![finding(ReviewSeverity::Error, 5, Some(9))]),
            "x",
        );
        let body = &req.comments[0].body;
        assert!(body.contains("Lines 5"));
        assert!(body.contains("9"));
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    fn single_line_range_does_not_include_range_label() {
        let req = request_for_head(
            &output("", vec![finding(ReviewSeverity::Error, 3, Some(3))]),
            "x",
        );
        let body = &req.comments[0].body;
        assert!(!body.contains("Lines"));
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    fn finding_body_includes_severity_label() {
        let req = request_for_head(
            &output("", vec![finding(ReviewSeverity::Error, 1, None)]),
            "x",
        );
        assert!(req.comments[0].body.to_lowercase().contains("error"));
    }

    #[test]
    fn walkthrough_appears_under_a_walkthrough_heading_in_review_body() {
        let out = ReviewOutput {
            summary: "TL;DR".into(),
            walkthrough: "- File `a.rs`: refactored\n- File `b.rs`: new tests".into(),
            mermaid: String::new(),
            findings: vec![],
        };
        let req = request_for_head(&out, "x");
        assert!(req.body.starts_with("**Comment**"));
        assert!(!req.body.contains("TL;DR"));
        assert!(req.body.contains("## Walkthrough"));
        assert!(req.body.contains("a.rs"));
    }

    #[test]
    fn metadata_only_blocker_and_summary_agree() {
        let out = output("Looks good", vec![]);
        let req = map_review(&out, &Posting::new("forgejo", "org/repo", 1, "x", ""), true);
        assert_eq!(req.event, ReviewEvent::RequestChanges);
        assert!(req.body.starts_with("**Changes requested**"));
        assert!(req.body.contains("metadata check also requires changes"));
        assert!(!req.body.contains("Looks good"));
    }

    #[test]
    fn mermaid_diagram_is_rendered_in_a_fenced_block() {
        let out = ReviewOutput {
            summary: "summary".into(),
            walkthrough: String::new(),
            mermaid: "graph TD\nA-->B".into(),
            findings: vec![],
        };
        let req = request_for_head(&out, "x");
        assert!(req.body.contains("```mermaid"));
        assert!(req.body.contains("graph TD"));
        assert!(req.body.contains("A-->B"));
        assert!(req.body.trim_end().ends_with("```"));
    }

    #[test]
    fn walkthrough_is_separated_from_the_posted_verdict() {
        let out = ReviewOutput {
            summary: String::new(),
            walkthrough: "all the details".into(),
            mermaid: String::new(),
            findings: vec![],
        };
        let req = request_for_head(&out, "x");
        assert!(req.body.starts_with("**Comment**"));
        assert!(req
            .body
            .contains("unavailable\n\n## Walkthrough\n\nall the details"));
    }

    #[test]
    fn oversized_body_is_truncated_with_marker() {
        // The schema doesn't bound walkthrough/mermaid length. A large
        // walkthrough can make the forge reject the create_review POST.
        let out = ReviewOutput {
            summary: String::new(),
            walkthrough: "x".repeat(50_000),
            mermaid: String::new(),
            findings: vec![],
        };
        let req = request_for_head(&out, "x");
        assert!(req.body.contains("[review body truncated]"));
        // Bounded by cap + framing.
        assert!(req.body.len() <= REVIEW_BODY_MAX_BYTES + 64);
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    fn oversized_finding_message_is_truncated() {
        // Per-finding message length isn't bounded by the schema.
        // A misbehaving LLM emitting 50 findings × 100 KiB message
        // each would 422 the create_review payload.
        let huge = "x".repeat(20_000);
        let finding = ReviewFinding {
            path: "src/x.rs".into(),
            line_start: 1,
            side: FindingSide::New,
            line_end: None,
            severity: ReviewSeverity::Error,
            message: huge,
            title: String::new(),
            category: ar_prompts::FindingCategory::Correctness,
        };
        let req = request_for_head(&output("ok", vec![finding]), "x");
        let comment_body = strip_marker(&req.comments[0].body);
        assert!(comment_body.contains("[truncated]"));
        assert!(
            comment_body.len() < FINDING_MESSAGE_MAX_BYTES + 64,
            "expected ≤ cap + framing, got {}",
            comment_body.len()
        );
    }

    #[test]
    fn body_under_cap_passes_through_unchanged() {
        let out = ReviewOutput {
            summary: "short summary".into(),
            walkthrough: "brief walkthrough".into(),
            mermaid: String::new(),
            findings: vec![],
        };
        let req = request_for_head(&out, "x");
        assert!(!req.body.contains("[review body truncated]"));
        assert!(req.body.contains("brief walkthrough"));
    }
}
