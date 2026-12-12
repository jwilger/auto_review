//! Deterministic, advisory merge recommendations. No host calls or model output parsing.
use ar_forge::ChangedFile;
use ar_prompts::ReviewSeverity;
use core::fmt;
use core::iter;
use globset::{Glob, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// Base-branch policy for automatic review events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Mode {
    /// Never submit an approval.
    Off,
    /// Approve an eligible review.
    On,
    /// Report eligibility without approving, except to clear a refused dismissal.
    #[default]
    Shadow,
}

/// Additional repository restrictions. Built-in sensitive paths always apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
#[expect(
    clippy::module_name_repetitions,
    reason = "ApprovalPolicy and ApprovalInputs identify the policy domain when imported into the pipeline"
)]
pub struct ApprovalPolicy {
    /// Empty allows any identified human author.
    pub allowed_authors: Vec<String>,
    /// Additional repository-relative globs.
    pub critical_paths: Vec<String>,
    /// Denied even when also allowed.
    pub exclude_authors: Vec<String>,
    /// Zero means unlimited.
    pub max_changed_files: usize,
    /// Zero means unlimited.
    pub max_changed_lines: u64,
    /// Errors always request changes.
    pub max_finding_severity: ReviewSeverity,
    /// Whether to act on a Ready recommendation.
    pub mode: Mode,
}

impl Default for ApprovalPolicy {
    #[inline]
    fn default() -> Self {
        Self {
            allowed_authors: Vec::new(),
            critical_paths: Vec::new(),
            exclude_authors: Vec::new(),
            max_changed_files: 0,
            max_changed_lines: 0,
            max_finding_severity: ReviewSeverity::Warning,
            mode: Mode::Shadow,
        }
    }
}

/// Final finding counts and unfiltered PR facts.
#[derive(Default)]
#[non_exhaustive]
#[expect(
    clippy::module_name_repetitions,
    reason = "ApprovalPolicy and ApprovalInputs identify the policy domain when imported into the pipeline"
)]
pub struct ApprovalInputs<'review> {
    /// Empty for a missing or deleted account.
    pub author_login: &'review str,
    /// Empty if the host cannot identify the reviewer.
    pub bot_login: &'review str,
    /// Complete PR inventory, including ignored files.
    pub changed_files: &'review [ChangedFile],
    /// Blocking findings.
    pub errors: usize,
    /// Additional reasons to defer to a human.
    pub flags: Vec<&'review str>,
    /// Raw delta when reviewing only the increment.
    pub increment: Option<&'review str>,
    /// Note findings.
    pub notes: usize,
    /// Warning findings.
    pub warnings: usize,
}

/// Human-readable explanation of a policy decision.
pub type Reason = String;

/// Deterministic eligibility, independent of the configured posting mode.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeRecommendation {
    /// At least one blocking finding survived review.
    ChangesRequested(Vec<Reason>),
    /// An eligibility check requires human attention.
    NeedsHumanReview(Vec<Reason>),
    /// No restrictions apply.
    Ready,
}

impl fmt::Display for MergeRecommendation {
    #[inline]
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow reason lists without explicit ref patterns"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => f.write_str("Ready"),
            Self::ChangesRequested(reasons) => {
                write!(f, "Changes requested — {}", reasons.join(", "))
            }
            Self::NeedsHumanReview(reasons) => {
                write!(f, "Needs human review — {}", reasons.join(", "))
            }
        }
    }
}

/// Count changed lines in hunks only, including content that starts with ++ or --.
fn delta_lines(diff: &str) -> u64 {
    let mut in_hunk = false;
    let mut count: u64 = 0;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
        }
        if in_hunk && line.starts_with(['+', '-']) {
            count = count.saturating_add(1);
        }
    }
    count
}

/// Match both sides of renames, choosing a stable path independent of host order.
fn critical_path<'review>(
    files: &'review [ChangedFile],
    policy: &ApprovalPolicy,
) -> Result<Option<&'review str>, globset::Error> {
    const BUILT_INS: &[&str] = &[
        ".auto_review.yaml",
        ".auto_review.yml",
        "**/AGENTS.md",
        "**/CLAUDE.md",
        "**/REVIEW.md",
        ".github/**",
        ".forgejo/**",
        ".gitea/**",
        ".cursor/**",
        ".claude/**",
        "**/CODEOWNERS",
    ];
    let mut builder = GlobSetBuilder::new();
    for pattern in BUILT_INS
        .iter()
        .copied()
        .chain(policy.critical_paths.iter().map(String::as_str))
    {
        builder.add(Glob::new(pattern)?);
    }
    let paths = builder.build()?;
    Ok(files
        .iter()
        .flat_map(|file| {
            iter::once(file.filename.as_str()).chain(file.previous_filename.as_deref())
        })
        .filter(|path| paths.is_match(path))
        .min())
}

/// First applicable restriction wins. A model cannot override this decision.
#[inline]
#[must_use = "render the recommendation with the verdict"]
pub fn recommend(inputs: &ApprovalInputs<'_>, policy: &ApprovalPolicy) -> MergeRecommendation {
    let human = |reason: &str| MergeRecommendation::NeedsHumanReview(vec![reason.to_owned()]);
    if inputs.errors > 0 {
        return MergeRecommendation::ChangesRequested(vec!["blocking findings".to_owned()]);
    }
    match critical_path(inputs.changed_files, policy) {
        Ok(Some(path)) => {
            return human(&format!(
                "critical path `{}`",
                path.escape_debug().to_string().replace('`', "&#96;")
            ))
        }
        Err(_) => return human("invalid critical path pattern"),
        Ok(None) => {}
    }
    if inputs.changed_files.iter().any(|file| {
        (file.status.eq_ignore_ascii_case("renamed") || file.status.eq_ignore_ascii_case("copied"))
            && file
                .previous_filename
                .as_deref()
                .is_none_or(|path| path.trim().is_empty())
    }) {
        return human("source path unavailable");
    }
    let author = inputs.author_login.trim();
    if author.is_empty() || inputs.bot_login.trim().is_empty() {
        return human("author or bot identity unavailable");
    }
    if author.eq_ignore_ascii_case(inputs.bot_login.trim()) {
        return human("authored by the review bot");
    }
    let matches = |login: &String| author.eq_ignore_ascii_case(login);
    if policy.exclude_authors.iter().any(matches)
        || (!policy.allowed_authors.is_empty() && !policy.allowed_authors.iter().any(matches))
    {
        return human("author excluded by policy");
    }
    if inputs.warnings > 0 && policy.max_finding_severity == ReviewSeverity::Note {
        return human("warning exceeds the finding severity limit");
    }
    if policy.max_changed_files > 0 && inputs.changed_files.len() > policy.max_changed_files {
        return human("changed file limit exceeded");
    }
    if policy.max_changed_lines > 0 {
        let lines = if let Some(diff) = inputs.increment {
            delta_lines(diff)
        } else {
            let mut total: u64 = 0;
            for file in inputs.changed_files {
                let (Some(added), Some(deleted)) = (file.additions, file.deletions) else {
                    return human("changed line counts unavailable");
                };
                total = total
                    .saturating_add(u64::from(added))
                    .saturating_add(u64::from(deleted));
            }
            total
        };
        if lines > policy.max_changed_lines {
            return human("changed line limit exceeded");
        }
    }
    if let Some(flag) = inputs.flags.first() {
        return human(flag);
    }
    MergeRecommendation::Ready
}

#[cfg(test)]
mod tests {
    use super::{recommend, ApprovalInputs, ApprovalPolicy, MergeRecommendation};
    use ar_forge::ChangedFile;
    use ar_prompts::ReviewSeverity;

    fn change(path: &str) -> ChangedFile {
        ChangedFile {
            filename: path.to_owned(),
            previous_filename: None,
            status: "modified".to_owned(),
            additions: Some(4),
            deletions: Some(2),
            changes: 6,
            patch: None,
        }
    }

    #[test]
    fn first_matching_rule_decides() {
        let policy = ApprovalPolicy::default();
        for (errors, path, author, expected) in [
            (1, ".github/test", "bot", "Changes requested"),
            (
                0,
                ".auto_review.yaml",
                "bot",
                "critical path `.auto_review.yaml`",
            ),
            (0, "AGENTS.md", "alice", "critical path `AGENTS.md`"),
            (0, "src/AGENTS.md", "alice", "critical path `src/AGENTS.md`"),
            (
                0,
                ".github/workflows/ci.yml",
                "alice",
                "critical path `.github/workflows/ci.yml`",
            ),
            (0, ".forgejo/a", "alice", "critical path `.forgejo/a`"),
            (0, "CODEOWNERS", "alice", "critical path `CODEOWNERS`"),
            (0, "lib.rs", "BOT", "authored by the review bot"),
            (0, "lib.rs", "", "identity unavailable"),
            (0, "lib.rs", "alice", "Ready"),
        ] {
            let inputs = ApprovalInputs {
                errors,
                changed_files: &[change(path)],
                author_login: author,
                bot_login: "bot",
                ..ApprovalInputs::default()
            };
            let result = recommend(&inputs, &policy);
            assert!(result.to_string().contains(expected), "{result}");
        }
    }

    #[test]
    fn limits_are_inclusive_and_delta_counts_only_hunk_lines() {
        let mut policy = ApprovalPolicy {
            max_changed_lines: 6,
            max_changed_files: 1,
            allowed_authors: vec!["ALICE".to_owned()],
            ..ApprovalPolicy::default()
        };
        let mut inputs = ApprovalInputs {
            author_login: "alice",
            bot_login: "bot",
            changed_files: &[change("a")],
            warnings: 1,
            ..ApprovalInputs::default()
        };
        assert_eq!(recommend(&inputs, &policy), MergeRecommendation::Ready);
        policy.max_changed_lines = 2;
        assert!(recommend(&inputs, &policy)
            .to_string()
            .contains("line limit"));
        inputs.increment =
            Some("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n---old\n+++new\n");
        assert_eq!(recommend(&inputs, &policy), MergeRecommendation::Ready);
        policy.max_changed_lines = 1;
        assert!(recommend(&inputs, &policy)
            .to_string()
            .contains("line limit"));
        policy.max_changed_lines = 0;
        policy.max_finding_severity = ReviewSeverity::Note;
        assert!(recommend(&inputs, &policy).to_string().contains("warning"));
        inputs.warnings = 0;
        let files = [change("a"), change("b")];
        inputs.changed_files = &files;
        assert!(recommend(&inputs, &policy)
            .to_string()
            .contains("file limit"));
        policy.exclude_authors.push("Alice".to_owned());
        assert!(recommend(&inputs, &policy).to_string().contains("excluded"));
        let mut rename = change("safe");
        rename.previous_filename = Some("db/schema".to_owned());
        let renamed = [rename];
        inputs.changed_files = &renamed;
        policy.critical_paths.push("db/**".to_owned());
        assert!(recommend(&inputs, &policy)
            .to_string()
            .contains("db/schema"));
    }
}
