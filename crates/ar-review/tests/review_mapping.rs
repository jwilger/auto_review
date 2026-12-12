use ar_forgejo::ReviewEvent;
use ar_prompts::{FindingSide, ReviewFinding, ReviewOutput, ReviewSeverity};
use ar_review::{
    fingerprint::{finding_id, fp_anchor, fp_text},
    output_to_review_request, Posting,
};

#[test]
#[expect(
    clippy::assert_is_empty,
    reason = "the emptiness assertion stays as written; this lint-only change leaves assertions unedited"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
fn clean_review_output_defaults_to_comment() {
    let output = ReviewOutput {
        summary: "lgtm".into(),
        walkthrough: String::new(),
        mermaid: String::new(),
        findings: Vec::new(),
    };

    let patch = "diff --git a/src/first.rs b/src/first.rs\n@@ -11,0 +12 @@\n+call()\n@@ -32,0 +34 @@\n+call()\n";
    let request = output_to_review_request(
        &output,
        &Posting::new("github", "org/repo", 7, "deadbeef", patch),
    );

    assert_eq!(request.event, ReviewEvent::Comment);
    assert_eq!(request.commit_id, "deadbeef");
    assert!(request.comments.is_empty());
}

#[test]
#[expect(
    clippy::indexing_slicing,
    reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
)]
#[expect(
    clippy::tests_outside_test_module,
    reason = "files under tests/ are separate integration-test crates built only by cargo test; a #[cfg(test)] module wrapper would add nothing"
)]
fn identical_blocker_text_at_distinct_lines_posts_both_comments() {
    let duplicate_message = "same actionable feedback";
    let output = ReviewOutput {
        summary: "duplicate findings".into(),
        walkthrough: String::new(),
        mermaid: String::new(),
        findings: vec![
            ReviewFinding {
                path: "src/first.rs".into(),
                line_start: 12,
                side: FindingSide::New,
                line_end: None,
                severity: ReviewSeverity::Error,
                message: duplicate_message.into(),
                title: String::new(),
                category: ar_prompts::FindingCategory::Correctness,
            },
            ReviewFinding {
                path: "src/first.rs".into(),
                line_start: 34,
                side: FindingSide::New,
                line_end: None,
                severity: ReviewSeverity::Error,
                message: duplicate_message.into(),
                title: String::new(),
                category: ar_prompts::FindingCategory::Correctness,
            },
        ],
    };

    let patch = "diff --git a/src/first.rs b/src/first.rs\n@@ -11,0 +12 @@\n+call()\n@@ -32,0 +34 @@\n+call()\n";
    let request = output_to_review_request(
        &output,
        &Posting::new("github", "org/repo", 7, "deadbeef", patch),
    );

    assert_eq!(request.event, ReviewEvent::RequestChanges);
    assert_eq!(request.comments.len(), 2);
    assert_eq!(request.comments[0].new_position, Some(12));
    assert_eq!(request.comments[1].new_position, Some(34));
    assert_ne!(request.comments[0].body, request.comments[1].body);
    let anchor = fp_anchor("src/first.rs", "correctness", "call()");
    let text = fp_text("src/first.rs", duplicate_message);
    let id = finding_id("github", "org/repo", 7, "deadbeef", &anchor, &text);
    assert!(request.comments[0]
        .body
        .ends_with(&format!("id={id} a={anchor} t={text} -->")));
    assert!(request.comments[1]
        .body
        .ends_with(&format!("a={anchor} t={text} -->")));
}
