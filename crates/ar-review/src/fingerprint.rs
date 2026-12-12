//! Stable v1 finding identity. Paths and run coordinates are exact. Only
//! free text is normalized, so case-sensitive repository paths stay distinct.

use sha2::{Digest as _, Sha256};

/// Hash a versioned, NUL-separated tuple and retain the requested hex prefix.
fn digest(fields: &[&str], length: usize) -> String {
    let mut hash = Sha256::new();
    hash.update(b"v1");
    for field in fields {
        hash.update([0]);
        hash.update(field.as_bytes());
    }
    let mut result = hex::encode(hash.finalize());
    result.truncate(length);
    result
}

/// Identify a concern by its code, independently of line numbers.
#[inline]
#[must_use = "hashing only returns the computed identity"]
pub fn fp_anchor(path: &str, category: &str, anchor_text: &str) -> String {
    digest(&[path, category, &normalize(anchor_text)], 12)
}

/// Identify the same description after superficial formatting edits.
#[inline]
#[must_use = "hashing only returns the computed identity"]
pub fn fp_text(path: &str, title_or_message: &str) -> String {
    digest(&[path, &normalize(title_or_message)], 12)
}

/// Scope the two stable fingerprints to one reviewed PR head.
#[inline]
#[must_use = "hashing only returns the computed identity"]
pub fn finding_id(
    provider: &str,
    owner_repo: &str,
    pr: u64,
    head_sha: &str,
    anchor: &str,
    text: &str,
) -> String {
    digest(
        &[
            provider,
            owner_repo,
            &pr.to_string(),
            head_sha,
            anchor,
            text,
        ],
        32,
    )
}

/// Keep the canonical ID for the first instance of a fingerprint pair.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(super) fn occurrence_id(id: String, occurrence: usize) -> String {
    if occurrence == 0 {
        id
    } else {
        digest(&[&id, &occurrence.to_string()], 32)
    }
}

/// Strip punctuation before collapsing whitespace so standalone punctuation
/// cannot introduce additional spaces.
fn normalize(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_fingerprints_preserve_paths_categories_and_words() {
        let anchor = fp_anchor("a.rs", "tests", "  Foo()  +\n BAR! ");
        assert_eq!(anchor, fp_anchor("a.rs", "tests", "foo bar"));
        assert_ne!(anchor, fp_anchor("A.rs", "tests", "foo bar"));
        assert_ne!(anchor, fp_anchor("a.rs", "style", "foo bar"));
        assert_ne!(anchor, fp_anchor("a.rs", "tests", "foo baz"));
        assert_eq!(fp_text("a.rs", " Foo,\t BAR."), fp_text("a.rs", "foo bar"));
        assert_ne!(fp_text("a.rs", "foo"), fp_text("b.rs", "foo"));
        assert_ne!(fp_text("a.rs", "foo"), fp_text("a.rs", "bar"));
    }

    #[test]
    fn versioned_hashes_match_known_vectors() {
        assert_eq!(fp_anchor("a.rs", "tests", "foo bar"), "178bdca63773");
        assert_eq!(fp_text("a.rs", "foo bar"), "5829b2e03d2c");
        assert_eq!(
            finding_id("github", "org/repo", 42, "head", "a", "t"),
            "ba7cc12f96d66e2b16d71c03f9ce0b7a"
        );
    }
}
