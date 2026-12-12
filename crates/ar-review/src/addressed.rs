//! Compare finding coordinates on the posted head with later edits.
use crate::ignored::{decode_path, extract_diff_path, has_file_delta, split_diff_sections};
use crate::scope::walk_edits;
use alloc::collections::BTreeSet;
use std::collections::HashMap;

/// Default padding on each side of a posted range.
pub const DEFAULT_CONTEXT: u32 = 3;

/// Whether a finding needs judgment against the final revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    FileDeleted,
    Touched,
    Untouched,
}

/// Changes to one file, measured on the posted side.
#[derive(Default)]
pub struct FileHunks {
    /// Old line numbers of removals and insertion points.
    edits: BTreeSet<u32>,
    /// A metadata change can affect a file-level finding without a hunk.
    file_delta: bool,
    /// A deletion or path change affects every anchor in the file.
    whole_file: Option<Region>,
}

impl FileHunks {
    /// Read Git headers only before the first hunk.
    fn parse(section: &str) -> Self {
        let mut file = Self {
            file_delta: has_file_delta(section),
            ..Self::default()
        };
        for line in section.lines().take_while(|line| !line.starts_with("@@ ")) {
            if line.starts_with("deleted file mode ") || line == "+++ /dev/null" {
                file.whole_file = Some(Region::FileDeleted);
                break;
            }
            if line.starts_with("rename from ")
                || line.starts_with("copy to ")
                || line.starts_with("new file mode ")
                || line == "--- /dev/null"
                || line.starts_with("Binary files ")
                || line == "GIT binary patch"
            {
                file.whole_file = Some(Region::Touched);
            }
        }
        if file.whole_file.is_some() {
            return file;
        }
        walk_edits(
            section,
            |_, _, _| {},
            |line, _| {
                file.edits.insert(line);
            },
        );
        file
    }
}

/// Git binary records have a length header, one or more base85 lines,
/// and a blank terminator. A reverse record can follow the forward one.
fn complete_binary_patch(section: &str) -> Option<()> {
    let (_, body) = section.split_once("\nGIT binary patch\n")?;
    let records = body.strip_suffix("\n\n")?.split("\n\n");
    for (index, record) in records.enumerate() {
        let (header, data) = record.split_once('\n')?;
        let size = header
            .strip_prefix("literal ")
            .or_else(|| header.strip_prefix("delta "))?;
        size.parse::<u64>().ok()?;
        if index > 1 || data.is_empty() {
            return None;
        }
        for line in data.lines() {
            let (prefix, encoded) = line.as_bytes().split_first()?;
            let bytes = match *prefix {
                b'A'..=b'Z' => prefix.checked_sub(b'A')?.checked_add(1)?,
                b'a'..=b'z' => prefix.checked_sub(b'a')?.checked_add(27)?,
                _ => return None,
            };
            if encoded.len() != usize::from(bytes.div_ceil(4)).checked_mul(5)?
                || !encoded
                    .as_chunks::<5>()
                    .0
                    .iter()
                    .copied()
                    .all(valid_binary_word)
            {
                return None;
            }
        }
    }
    Some(())
}

/// An incomplete response cannot prove that later edits are absent.
fn complete_hunks(section: &str) -> Option<()> {
    let mut remaining = None;
    for line in section.lines().skip(1) {
        if line == "GIT binary patch" && remaining.is_none() {
            return complete_binary_patch(section);
        }
        if line.starts_with("@@") {
            if remaining.is_some_and(|counts| counts != (0, 0)) {
                return None;
            }
            let mut parts = line.strip_prefix("@@ ")?.split_ascii_whitespace();
            let old = hunk_count(parts.next()?.strip_prefix('-')?)?;
            let new = hunk_count(parts.next()?.strip_prefix('+')?)?;
            if parts.next()? != "@@" || (old == 0 && new == 0) {
                return None;
            }
            remaining = Some((old, new));
            continue;
        }
        if let Some(&mut (ref mut old, ref mut new)) = remaining.as_mut() {
            match *line.as_bytes().first()? {
                b'+' => *new = new.checked_sub(1)?,
                b'-' => *old = old.checked_sub(1)?,
                b' ' => {
                    *old = old.checked_sub(1)?;
                    *new = new.checked_sub(1)?;
                }
                b'\\' if line == r"\ No newline at end of file" => (),
                _ => return None,
            }
        }
    }
    match remaining {
        Some((0, 0)) => Some(()),
        None if metadata_change(section) => Some(()),
        _ => None,
    }
}

/// Unified diffs omit the count for a single line.
fn hunk_count(range: &str) -> Option<u32> {
    let (start_text, count_text) = range.split_once(',').unwrap_or((range, "1"));
    let start = start_text.parse::<u32>().ok()?;
    let count = count_text.parse::<u32>().ok()?;
    (count == 0 || start > 0).then_some(count)
}

/// A mode-only edit or path operation needs no text hunk. A plain
/// index line or a pair of text file headers cannot establish that.
fn metadata_change(section: &str) -> bool {
    let mut copied = false;
    let mut index = false;
    let mut whole_file = false;
    for line in section.lines().skip(1) {
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            return false;
        }
        whole_file |= line.starts_with("Binary files ") && line.ends_with(" differ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("new file mode ")
            || (copied && line.starts_with("copy to "));
        copied |= line.starts_with("copy from ");
        index |= line.starts_with("index ");
    }
    whole_file || (!index && has_file_delta(section))
}

/// Index a Git compare diff once by posted path. A copy leaves its source
/// intact. A rename moves the anchor even if its text is unchanged.
/// An empty comparison is valid, but an unusable body or an unreadable
/// file header cannot establish that the posted files were untouched.
#[inline]
#[must_use = "the index carries the preimage coordinates"]
pub fn compare_files(diff: &str) -> Option<HashMap<String, FileHunks>> {
    if !diff.is_empty() && !diff.starts_with("diff --git ") {
        return None;
    }
    let mut files = HashMap::<String, FileHunks>::new();
    for section in split_diff_sections(diff) {
        complete_hunks(section)?;
        let mut headers = section.lines().take_while(|line| !line.starts_with("@@ "));
        // A finding on a removed path can be addressed by restoring
        // that path. Keep the destination as well as the rename source.
        if let Some(source) = headers.find_map(|line| line.strip_prefix("rename from ")) {
            let path = decode_path(source, "")?;
            files
                .entry(path.into_owned())
                .or_default()
                .whole_file
                .get_or_insert(Region::Touched);
        }
        let path = extract_diff_path(section)?;
        // Git can delete or rename a file and add another at its old path.
        let file = files.entry(path.into_owned()).or_default();
        let change = FileHunks::parse(section);
        if file.whole_file.is_none() || change.whole_file == Some(Region::FileDeleted) {
            *file = change;
        }
    }
    Some(files)
}

/// Test an inclusive posted range with saturating context. A zero line
/// denotes a file-level finding. An absent file has no changes.
#[inline]
#[must_use = "only the returned region describes whether judgment is needed"]
pub fn region_touched(
    file_hunks: &FileHunks,
    line_start: u32,
    line_end: Option<u32>,
    context: u32,
) -> Region {
    if let Some(region) = file_hunks.whole_file {
        return region;
    }
    let first = line_start.saturating_sub(context);
    let last = line_end
        .unwrap_or(line_start)
        .max(line_start)
        .saturating_add(context);
    if (line_start == 0 && (file_hunks.file_delta || !file_hunks.edits.is_empty()))
        || file_hunks.edits.range(first..=last).next().is_some()
    {
        Region::Touched
    } else {
        Region::Untouched
    }
}

/// Each Git base85 group encodes an unsigned four-byte word.
fn valid_binary_word(group: [u8; 5]) -> bool {
    const DIGITS: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    group
        .iter()
        .try_fold(0, |value: u32, byte| {
            let digit = DIGITS.iter().position(|candidate| candidate == byte)?;
            value
                .checked_mul(85)?
                .checked_add(u32::try_from(digit).ok()?)
        })
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::{region_touched, FileHunks, Region};
    #[test]
    fn mode_change_touches_only_a_file_level_finding() {
        let file = FileHunks::parse("diff --git a/p b/p\nold mode 100644\nnew mode 100755\n");
        assert_eq!(region_touched(&file, 0, None, 3), Region::Touched);
        assert_eq!(region_touched(&file, 10, None, 3), Region::Untouched);
    }

    #[test]
    fn old_side_edits_exclude_unchanged_hunk_context() {
        for (patch, expected) in [
            ("@@ -6 +6 @@\n-before\n+after", Region::Untouched),
            ("@@ -7 +7 @@\n-before\n+after", Region::Touched),
            ("@@ -10 +300 @@\n-before\n+after", Region::Touched),
            ("@@ -15 +15 @@\n-before\n+after", Region::Touched),
            (
                "@@ -15,2 +15,2 @@\n context\n-before\n+after",
                Region::Untouched,
            ),
            // Both forms insert after 15, outside the padded range.
            ("@@ -15,0 +16 @@\n+inserted", Region::Untouched),
            ("@@ -15 +15,2 @@\n context\n+inserted", Region::Untouched),
            ("@@ -14,0 +15 @@\n+inserted", Region::Touched),
            ("@@ -14 +14,2 @@\n context\n+inserted", Region::Touched),
            ("@@ -11,0 +12 @@\n+inserted", Region::Touched),
            (
                "@@ -2,0 +3,20 @@\n+new\n@@ -12 +32,0 @@\n-old",
                Region::Touched,
            ),
            ("deleted file mode 100644", Region::FileDeleted),
            ("--- a/p\n+++ /dev/null", Region::FileDeleted),
            ("rename from p\nrename to q", Region::Touched),
        ] {
            assert_eq!(
                region_touched(&FileHunks::parse(patch), 10, Some(12), 3),
                expected,
                "{patch}"
            );
        }
    }
}
