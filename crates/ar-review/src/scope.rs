//! Map finding anchors to actual edits in the full pull-request diff.

use crate::ignored::{extract_diff_path, has_file_delta, split_diff_sections};
use alloc::borrow::Cow;
use ar_prompts::{FindingSide, ReviewFinding};
use std::collections::HashMap;

/// Reviewable line and file-level edits in a file patch.
#[derive(Default)]
pub struct FileEdits {
    /// Added lines in the new file.
    added: Vec<u32>,
    /// Removed lines in the old file.
    deleted: Vec<u32>,
    /// Explicit rename or mode change, independent of line edits.
    file_delta: bool,
}

/// Index of changed files and reviewable edits in the PR patch.
pub struct PrScope<'diff>(HashMap<Cow<'diff, str>, FileEdits>);

impl<'diff> PrScope<'diff> {
    /// Test whether this side and line identify an actual edit in the patch.
    /// Line zero names a file-level edit, not a position for an inline comment.
    pub fn contains_edit(&self, finding: &ReviewFinding) -> bool {
        self.0.get(finding.path.as_str()).is_some_and(|edits| {
            if finding.line_start == 0 {
                return edits.file_delta
                    && finding.side == FindingSide::New
                    && finding.line_end.is_none();
            }
            let lines = match finding.side {
                FindingSide::Old => &edits.deleted,
                FindingSide::New => &edits.added,
                _ => return false,
            };
            lines.binary_search(&finding.line_start).is_ok()
        })
    }

    /// Test whether the PR patch includes a file section for this path.
    pub fn contains_path(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }

    /// Index the actual edits in a unified Git patch.
    pub fn from_diff(diff: &'diff str) -> Self {
        Self(
            split_diff_sections(diff)
                .into_iter()
                .filter_map(|section| {
                    Some((
                        extract_diff_path(section)?,
                        file_edits(section, |_, _, _| {}),
                    ))
                })
                .collect(),
        )
    }
}

/// A zero-length range names the line *before* the insertion point.
fn range_start(range: &str, prefix: char) -> Option<u32> {
    let coordinates = range.strip_prefix(prefix)?;
    let (start_text, count_text) = coordinates.split_once(',').unwrap_or((coordinates, "1"));
    let start: u32 = start_text.parse().ok()?;
    let count: u32 = count_text.parse().ok()?;
    Some(if count == 0 {
        start.saturating_add(1)
    } else {
        start
    })
}

/// Walk hunk lines, advancing each side only when that side contains the line.
pub fn file_edits<'line>(
    section: &'line str,
    visit: impl FnMut(FindingSide, u32, &'line str),
) -> FileEdits {
    walk_edits(section, visit, |_, _| {})
}

/// Report removals and pure insertions in preimage coordinates. Added lines in
/// a replacement belong to its removals, not to the unchanged line after it.
pub fn walk_edits<'line>(
    section: &'line str,
    visit: impl FnMut(FindingSide, u32, &'line str),
    old_edit: impl FnMut(u32, u32),
) -> FileEdits {
    walk_patch(section, visit, old_edit, |_, _| {})
}

/// Observe the cursor before and after each line to project old ranges,
/// including endpoints that fall in an unchanged gap between hunks.
fn walk_patch<'line>(
    section: &'line str,
    mut visit: impl FnMut(FindingSide, u32, &'line str),
    mut old_edit: impl FnMut(u32, u32),
    mut cursor: impl FnMut(u32, u32),
) -> FileEdits {
    let mut edits = FileEdits {
        file_delta: has_file_delta(section),
        ..FileEdits::default()
    };
    let mut position = None;
    let mut replacing = false;
    for line in section.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            replacing = false;
            position = (|| {
                let mut ranges = header.split_ascii_whitespace();
                Some((
                    range_start(ranges.next()?, '-')?,
                    range_start(ranges.next()?, '+')?,
                ))
            })();
            continue;
        }
        let Some(&mut (ref mut old, ref mut new)) = position.as_mut() else {
            continue;
        };
        cursor(*old, *new);
        if let Some(content) = line.strip_prefix(['+', ' ']) {
            visit(FindingSide::New, *new, content);
        }
        if let Some(content) = line.strip_prefix(['-', ' ']) {
            visit(FindingSide::Old, *old, content);
        }
        match line.as_bytes().first().copied() {
            Some(b'+') => {
                if !replacing {
                    old_edit(*old, *new);
                }
                edits.added.push(*new);
                *new = new.saturating_add(1);
            }
            Some(b'-') => {
                replacing = true;
                old_edit(*old, *new);
                edits.deleted.push(*old);
                *old = old.saturating_add(1);
            }
            Some(b' ') => {
                replacing = false;
                *old = old.saturating_add(1);
                *new = new.saturating_add(1);
            }
            Some(b'\\') => (), // no-newline marker; consumes neither side
            _ => {
                position = None;
                continue;
            }
        }
        cursor(*old, *new);
    }
    edits.added.sort_unstable();
    edits.deleted.sort_unstable();
    edits
}

/// A deletion is posted on the old side of the review patch. Anchor its
/// stored range at the gap on the reviewed head for future comparisons.
pub fn posted_range(diff: &str, finding: &ReviewFinding) -> (u32, Option<u32>) {
    let mut range = (finding.line_start, finding.line_end);
    if finding.side != FindingSide::Old {
        return range;
    }
    let Some(section) = split_diff_sections(diff)
        .into_iter()
        .find(|section| extract_diff_path(section).as_deref() == Some(finding.path.as_str()))
    else {
        return range;
    };
    walk_patch(
        section,
        |_, _, _| {},
        |_, _| {},
        |old, new| {
            // A deletion advances only the old cursor. Every removed line
            // maps to the gap before the replacement. Surviving lines shift
            // by the net change up to their own position.
            if let Some(distance) = finding.line_start.checked_sub(old) {
                range.0 = new.saturating_add(distance);
            }
            if let Some(distance) = finding.line_end.and_then(|end| end.checked_sub(old)) {
                range.1 = Some(new.saturating_add(distance));
            }
        },
    );
    range
}
