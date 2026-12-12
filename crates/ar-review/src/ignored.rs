//! Filter changed files and unified-diff content by gitignore-style globs.
//!
//! Used by the orchestrator to honor `.auto_review.yaml`'s `ignored_paths`
//! list. The matcher is `globset`-based and tolerates malformed patterns
//! by skipping them (with a log warning) so a single bad entry doesn't
//! break the whole filter.

use alloc::borrow::Cow;
use alloc::collections::BTreeSet;
use ar_forge::ChangedFile;
use ar_index::sensitive::is_credential_path;
use core::iter;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Fixed placeholder for one withheld file section.
pub const CREDENTIAL_HUNKS_WITHHELD: &str = "[contents withheld: credential-like path]";

/// Compile a list of glob patterns into a [`GlobSet`]. Patterns that fail
/// to compile are dropped with a warning log; the resulting matcher
/// covers the survivors.
#[inline]
#[must_use = "building the matcher has no side effects beyond warnings; the set is the result"]
pub fn build_glob_set(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        match Glob::new(pattern) {
            Ok(glob) => {
                builder.add(glob);
            }
            Err(err) => {
                tracing::warn!(pattern, error = %err, "ignoring malformed glob pattern");
            }
        }
    }
    builder.build().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "failed to build glob set; using empty matcher");
        GlobSet::empty()
    })
}

/// Drop any [`ChangedFile`] whose `filename` matches the glob set.
#[inline]
#[must_use = "filtering has no side effects; the surviving files are the only result"]
pub fn filter_changed_files(files: &[ChangedFile], ignored: &GlobSet) -> Vec<ChangedFile> {
    if ignored.is_empty() {
        return files.to_vec();
    }
    files
        .iter()
        .filter(|file| !ignored.is_match(&file.filename))
        .cloned()
        .collect()
}

/// Strip per-file diff sections whose path matches the glob set.
///
/// Recognizes file boundaries via the `diff --git ` marker (only at line
/// starts). The path is extracted from `diff --git a/<path> b/<path>`;
/// when extraction fails, the section is kept (fail-open).
#[inline]
#[must_use = "filtering has no side effects; the filtered diff is the only result"]
pub fn filter_diff_paths(diff: &str, ignored: &GlobSet) -> String {
    if ignored.is_empty() {
        return diff.to_owned();
    }
    let sections = split_diff_sections(diff);
    if sections.is_empty() {
        return diff.to_owned();
    }

    let mut out = String::with_capacity(diff.len());
    let mut omitted: usize = 0;
    for section in sections {
        match extract_diff_path(section) {
            Some(path) if ignored.is_match(path.as_ref()) => omitted = omitted.saturating_add(1),
            _ => out.push_str(section),
        }
    }

    append_ignored_note(&mut out, omitted);
    out
}

/// Record the count from configured ignore globs after rendering the surviving files.
fn append_ignored_note(out: &mut String, omitted: usize) {
    if omitted > 0 {
        #[expect(
            clippy::format_push_string,
            reason = "a single trailing note per filtered diff; write! into a String returns an \
                      infallible fmt::Result that would have to be discarded"
        )]
        out.push_str(&format!(
            "\n[auto_review: omitted {omitted} file section(s) matching ignored_paths]\n"
        ));
    }
}

/// Replace credential-like file contents with a marker and return the
/// sorted, deduplicated paths that triggered withholding.
#[inline]
#[must_use = "use the safe diff at model boundaries and the paths for the author notice"]
pub fn withhold_credential_hunks(diff: &str) -> (String, Vec<String>) {
    prepare_review_diff(diff, None)
}

/// Collect withheld paths before applying configured globs to the original paths.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn withhold_and_filter_diff_paths(
    diff: &str,
    ignored: &GlobSet,
) -> (String, Vec<String>) {
    prepare_review_diff(diff, Some(ignored))
}

/// Classify raw sections before rendering the diff with optional path pruning.
fn prepare_review_diff(diff: &str, ignore_matcher: Option<&GlobSet>) -> (String, Vec<String>) {
    let sections = split_diff_sections(diff);
    if sections.is_empty() {
        return (diff.to_owned(), Vec::new());
    }

    let ignored = ignore_matcher.filter(|matcher| !matcher.is_empty());
    let mut output = String::with_capacity(diff.len());
    if ignored.is_none() {
        let section_bytes = sections.iter().map(|section| section.len()).sum::<usize>();
        let preamble = diff
            .get(..diff.len().saturating_sub(section_bytes))
            .unwrap_or_default();
        output.push_str(preamble);
    }
    let mut omitted: usize = 0;
    let mut withheld = BTreeSet::new();
    for section in sections {
        let (header, rest) = section.split_once('\n').unwrap_or((section, ""));
        let paths = credential_section_paths(header.trim_end_matches('\r'), rest);
        let credential_like = !paths.is_empty();
        withheld.extend(paths);

        // The raw section can identify a rename target more precisely than
        // its space-delimited diff header after the contents are withheld.
        if ignored.is_some_and(|matcher| {
            extract_diff_path(section).is_some_and(|path| matcher.is_match(path.as_ref()))
        }) {
            omitted = omitted.saturating_add(1);
        } else if credential_like {
            output.push_str(header);
            output.push('\n');
            output.push_str(CREDENTIAL_HUNKS_WITHHELD);
            output.push('\n');
        } else {
            output.push_str(section);
        }
    }
    append_ignored_note(&mut output, omitted);
    (output, withheld.into_iter().collect())
}

/// Both sides matter when a credential file moves into or out of a safe path.
/// Prefer explicit paths over the ambiguous space-separated header.
fn credential_section_paths<'diff>(header: &'diff str, rest: &'diff str) -> Vec<String> {
    let mut old = None;
    let mut new = None;
    for line in rest.lines().take_while(|line| {
        !line.starts_with("@@") && *line != "GIT binary patch" && !line.starts_with("Binary files ")
    }) {
        if let Some(token) = line.strip_prefix("--- ") {
            old = decode_credential_path(token.trim_end_matches('\t'), "a/");
        } else if let Some(token) = line.strip_prefix("+++ ") {
            new = decode_credential_path(token.trim_end_matches('\t'), "b/");
            break;
        } else if let Some(token) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("copy from "))
        {
            old = decode_credential_path(token, "");
        } else if let Some(token) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            new = decode_credential_path(token, "");
        } else {
            // Other extended headers carry no file path.
        }
    }
    if let Some((left, right)) = header
        .strip_prefix("diff --git ")
        .and_then(split_diff_header)
    {
        old = old.or_else(|| decode_credential_path(left, "a/"));
        new = new.or_else(|| decode_credential_path(right, "b/"));
    }
    old.into_iter()
        .chain(new)
        .filter(|path| is_credential_path(path))
        .map(Cow::into_owned)
        .collect()
}

/// Split the two path tokens in a Git header when no extended headers supply
/// the paths. An identical unquoted name can itself contain a separator.
fn split_diff_header(header: &str) -> Option<(&str, &str)> {
    if let Some((left, right)) = header.split_at_checked(header.len().div_euclid(2)) {
        if left.strip_prefix("a/") == right.strip_prefix(" b/") && left.starts_with("a/") {
            return Some((left, right.strip_prefix(' ')?));
        }
    }
    if let Some((left, _)) = header.rsplit_once(" \"b/") {
        return Some((left, header.strip_prefix(left)?.strip_prefix(' ')?));
    }
    if let Some((left_without_quote, _)) = header.split_once("\" b/") {
        let (left, _) = header.split_at_checked(left_without_quote.len().saturating_add(1))?;
        let right = header.strip_prefix(left)?.strip_prefix(' ')?;
        return Some((left, right));
    }
    let (left, _) = header.rsplit_once(" b/")?;
    Some((left, header.strip_prefix(left)?.strip_prefix(' ')?))
}

/// Apply the policy even when Git quotes a non-UTF-8 name component.
fn decode_credential_path<'path>(token: &'path str, prefix: &str) -> Option<Cow<'path, str>> {
    if let Some(quoted) = token.strip_prefix('"') {
        let value = quoted.strip_suffix('"')?.strip_prefix(prefix)?;
        let decoded = decode_quoted_bytes(value)?;
        Some(Cow::Owned(String::from_utf8_lossy(&decoded).into_owned()))
    } else {
        decode_path(token, prefix)
    }
}

/// Return the new-side filenames named by each per-file diff section.
#[inline]
pub fn diff_changed_paths(diff: &str) -> Vec<String> {
    split_diff_sections(diff)
        .into_iter()
        .filter_map(extract_diff_path)
        .map(Cow::into_owned)
        .collect()
}

/// Whether the raw diff includes a rename away from an exact path.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(crate) fn diff_renames_from(diff: &str, name: &str) -> bool {
    split_diff_sections(diff).into_iter().any(|section| {
        section
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("@@"))
            .filter_map(|line| line.strip_prefix("rename from "))
            .any(|token| decode_path(token, "").as_deref() == Some(name))
    })
}

/// Split `diff` into per-file sections, each starting at a `diff --git `
/// marker at the start of a line. Returns no sections when no marker exists.
#[inline]
#[must_use = "the resulting file sections are not used unless returned"]
pub fn split_diff_sections(diff: &str) -> Vec<&str> {
    /// Header that opens each file section of a unified git diff.
    const MARKER: &str = "diff --git ";
    let starts: Vec<usize> = diff
        .match_indices(MARKER)
        .map(|(abs, _)| abs)
        .filter(|abs| {
            abs.checked_sub(1)
                .and_then(|prev| diff.as_bytes().get(prev))
                .is_none_or(|byte| *byte == b'\n')
        })
        .collect();
    let ends = starts.iter().skip(1).copied().chain(iter::once(diff.len()));
    starts
        .iter()
        .copied()
        .zip(ends)
        .filter_map(|(begin, end)| diff.get(begin..end))
        .collect()
}

/// Extract the postimage path, or the preimage path for a deleted file.
#[inline]
#[must_use = "the path is not used unless returned"]
pub fn extract_diff_path(section: &str) -> Option<Cow<'_, str>> {
    let mut lines = section.lines();
    let header = lines.next()?.strip_prefix("diff --git ")?;
    let mut old = None;
    for line in lines.take_while(|line| !line.starts_with("@@ ")) {
        if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            return decode_path(path, "");
        }
        if let Some(path) = line.strip_prefix("--- ") {
            old = decode_path(path.trim_end_matches('\t'), "a/");
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            return if path == "/dev/null" {
                old
            } else {
                decode_path(path.trim_end_matches('\t'), "b/")
            };
        }
    }
    let (_, token) = split_diff_header(header)?;
    decode_path(token, "b/")
}

/// Whether paired Git extended headers prove a rename or mode change.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn has_file_delta(section: &str) -> bool {
    let mut old_path = None;
    let mut new_path = None;
    let mut old_mode = None;
    let mut new_mode = None;
    for line in section.lines().skip(1) {
        if line.starts_with("@@ ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("Binary files ")
            || line == "GIT binary patch"
        {
            break;
        }
        if let Some(token) = line.strip_prefix("rename from ") {
            old_path = decode_path(token, "").filter(|path| !path.is_empty());
        } else if let Some(token) = line.strip_prefix("rename to ") {
            new_path = decode_path(token, "").filter(|path| !path.is_empty());
        } else if let Some(mode) = line.strip_prefix("old mode ") {
            old_mode = Some(mode).filter(|value| valid_git_mode(value));
        } else if let Some(mode) = line.strip_prefix("new mode ") {
            new_mode = Some(mode).filter(|value| valid_git_mode(value));
        } else {
            // Other extended headers do not establish a rename or mode change.
        }
    }
    old_path.zip(new_path).is_some_and(|(old, new)| old != new)
        || old_mode.zip(new_mode).is_some_and(|(old, new)| old != new)
}

/// Recognize Git's regular file permissions, symlink and gitlink modes.
fn valid_git_mode(mode: &str) -> bool {
    matches!(mode, "120000" | "160000")
        || mode.strip_prefix("100").is_some_and(|bits| {
            bits.len() == 3 && bits.bytes().all(|byte| octal_digit(byte).is_some())
        })
}

/// Remove the diff prefix and decode quoting if Git used it.
#[expect(
    clippy::pub_with_shorthand,
    reason = "share the Git path decoder with the compare index"
)]
pub(super) fn decode_path<'path>(token: &'path str, prefix: &str) -> Option<Cow<'path, str>> {
    if let Some(quoted) = token.strip_prefix('"') {
        let value = quoted.strip_suffix('"')?.strip_prefix(prefix)?;
        decode_quoted(value).map(Cow::Owned)
    } else {
        token.strip_prefix(prefix).map(Cow::Borrowed)
    }
}

/// Decode Git's C-style path escapes, including octal-encoded UTF-8 bytes.
fn decode_quoted(value: &str) -> Option<String> {
    String::from_utf8(decode_quoted_bytes(value)?).ok()
}

/// Return the raw bytes in a Git C-quoted path.
fn decode_quoted_bytes(value: &str) -> Option<Vec<u8>> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        let unescaped = if byte == b'\\' {
            match bytes.next()? {
                first @ b'0'..=b'3' => {
                    let second = octal_digit(bytes.next()?)?;
                    let third = octal_digit(bytes.next()?)?;
                    first.wrapping_sub(b'0').wrapping_shl(6) | second.wrapping_shl(3) | third
                }
                escape @ (b'"' | b'\\') => escape,
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'v' => 11,
                _ => return None,
            }
        } else {
            byte
        };
        decoded.push(unescaped);
    }
    Some(decoded)
}

/// Convert one validated octal byte digit.
fn octal_digit(byte: u8) -> Option<u8> {
    (b'0'..=b'7')
        .contains(&byte)
        .then(|| byte.wrapping_sub(b'0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf(name: &str) -> ChangedFile {
        ChangedFile {
            filename: name.into(),
            status: "modified".into(),
            additions: Some(0),
            deletions: Some(0),
            changes: 0,
            patch: None,
            previous_filename: None,
        }
    }

    #[test]
    fn withholds_both_paths_of_a_rename_without_touching_a_template() {
        let moved = "diff --git a/.env b/keys/private.pem\n\
                     similarity index 77%\n\
                     rename from .env\nrename to keys/private.pem\n\
                     --- a/.env\n+++ b/keys/private.pem\n\
                     @@ -1 +1 @@\n-DUMMY_OLD_VALUE\n+DUMMY_NEW_VALUE\n";
        let template = "diff --git a/.env.template b/.env.template\n\
                        --- a/.env.template\n+++ b/.env.template\n\
                        @@ -1 +1 @@\n-old\n+++ b/.env\n";
        let input = format!("banner\n{moved}{template}");
        let (safe, withheld) = withhold_credential_hunks(&input);

        assert_eq!(
            safe,
            format!(
                "banner\ndiff --git a/.env b/keys/private.pem\n{CREDENTIAL_HUNKS_WITHHELD}\n{template}"
            )
        );
        assert_eq!(withheld, [".env", "keys/private.pem"]);
    }

    #[test]
    fn withholds_quoted_deleted_paths_and_header_only_sections() {
        let diff = "diff --git \"a/dir\\377/.env\" \"b/dir\\377/.env\"\n\
                    --- \"a/dir\\377/.env\"\n+++ /dev/null\n\
                    @@ -1 +0,0 @@\n-DUMMY_DELETED_VALUE\n\
                    diff --git a/foo b/part/.env b/foo b/part/.env\n\
                    GIT binary patch\nliteral 8\nDUMMY_BINARY_VALUE";
        let (safe, withheld) = withhold_credential_hunks(diff);

        assert_eq!(safe.matches(CREDENTIAL_HUNKS_WITHHELD).count(), 2);
        assert!(!safe.contains("DUMMY_"));
        assert_eq!(withheld, ["dir\u{fffd}/.env", "foo b/part/.env"]);
    }

    #[test]
    fn empty_glob_set_passes_files_through_unchanged() {
        let set = build_glob_set(&[]);
        let files = vec![cf("a.rs"), cf("vendor/x.go")];
        let kept = filter_changed_files(&files, &set);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn glob_filters_matching_files() {
        let set = build_glob_set(&["vendor/**".into()]);
        let files = vec![cf("a.rs"), cf("vendor/x.go"), cf("vendor/sub/y.go")];
        let kept = filter_changed_files(&files, &set);
        let names: Vec<&str> = kept.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(names, vec!["a.rs"]);
    }

    #[test]
    fn malformed_pattern_is_skipped_silently() {
        // `[` without a matching `]` is invalid; the other pattern still
        // compiles and is honored.
        let set = build_glob_set(&["[invalid".into(), "*.lock".into()]);
        let files = vec![cf("Cargo.lock"), cf("src/main.rs")];
        let kept = filter_changed_files(&files, &set);
        let names: Vec<&str> = kept.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(names, vec!["src/main.rs"]);
    }

    #[test]
    fn filter_diff_paths_drops_matching_sections() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
@@ -1 +1 @@
-old
+new
diff --git a/vendor/x.go b/vendor/x.go
@@ -1 +1 @@
-old
+new
";
        let set = build_glob_set(&["vendor/**".into()]);
        let out = filter_diff_paths(diff, &set);
        assert!(out.contains("src/main.rs"));
        assert!(!out.contains("vendor/x.go"));
        assert!(out.contains("omitted 1"));
    }

    #[test]
    fn filter_diff_paths_with_empty_set_returns_diff_unchanged() {
        let diff = "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\n";
        let set = build_glob_set(&[]);
        assert_eq!(filter_diff_paths(diff, &set), diff);
    }

    #[test]
    fn filter_diff_paths_with_no_markers_returns_input_unchanged() {
        let diff = "this is not a diff";
        let set = build_glob_set(&["*".into()]);
        assert_eq!(filter_diff_paths(diff, &set), diff);
    }

    #[test]
    fn extract_diff_path_handles_typical_header() {
        assert_eq!(
            extract_diff_path("diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n").as_deref(),
            Some("src/main.rs")
        );
    }

    #[test]
    fn extract_diff_path_handles_path_with_directories() {
        assert_eq!(
            extract_diff_path("diff --git a/deep/nested/path.go b/deep/nested/path.go\n")
                .as_deref(),
            Some("deep/nested/path.go")
        );
    }

    #[test]
    fn extract_diff_path_returns_none_on_malformed_header() {
        assert!(extract_diff_path("not a header").is_none());
        assert!(extract_diff_path("diff --git only-a-side\n").is_none());
    }

    #[test]
    fn extract_diff_path_handles_quoted_path_with_spaces() {
        // git's default core.quotepath=true emits `"a/path" "b/path"`
        // for paths with spaces / special chars. Without quoted-form
        // support, the section's path-based filter would silently
        // fall through and ignored_paths globs wouldn't match.
        let section = "diff --git \"a/My File.txt\" \"b/My File.txt\"\n";
        assert_eq!(extract_diff_path(section).as_deref(), Some("My File.txt"));
    }

    #[test]
    fn extract_diff_path_handles_mode_change_with_separator_in_path() {
        let section =
            "diff --git a/tool b/run.sh b/tool b/run.sh\nold mode 100644\nnew mode 100755\n";
        assert_eq!(extract_diff_path(section).as_deref(), Some("tool b/run.sh"));
    }

    #[test]
    fn extract_diff_path_handles_quoted_rename() {
        let section = "diff --git \"a/old name.rs\" \"b/new name.rs\"\n";
        assert_eq!(extract_diff_path(section).as_deref(), Some("new name.rs"));
    }
}
