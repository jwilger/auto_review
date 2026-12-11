//! Advisory strict validation of repository configuration changed by a PR.

use crate::config::{parse_repo_config_strict, RepoConfigStrictError};
use crate::diff::char_boundary_prefix;
use crate::ignored::{diff_changed_paths, diff_renames_from};
use crate::trusted_files::{MAX_TRUSTED_FILE_BYTES, REPO_CONFIG_FILE_NAMES};
use crate::workspace::PreparedWorkspace;
use ar_forge::ChangedFile;
use core::fmt::{self, Formatter, Write as _};
use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess, VariantAccess as _,
    Visitor,
};

/// Remaining validation budget, or None once exhausted. Charge each node
/// as well as text so collections of empty values are bounded too.
struct ExpansionBudget {
    /// Serde reports numeric values without their original spelling. A typed
    /// string field can retain that entire spelling, so bound its decoded length.
    numeric_bytes: usize,
    /// Remaining units, or None once exhausted.
    remaining: Option<usize>,
}

impl ExpansionBudget {
    /// Stop the traversal at the first over-budget value.
    fn charge<E>(&mut self, bytes: usize) -> Result<(), E>
    where
        E: Error,
    {
        self.remaining = self.remaining.and_then(|left| left.checked_sub(bytes));
        self.remaining
            .map(|_left| ())
            .ok_or_else(|| E::custom("YAML expansion limit exceeded"))
    }
}

impl<'de> DeserializeSeed<'de> for &mut ExpansionBudget {
    type Value = ();

    #[inline]
    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        self.charge(16)?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut ExpansionBudget {
    type Value = ();

    #[inline]
    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML value")
    }

    #[inline]
    fn visit_bool<E>(self, _value: bool) -> Result<(), E> {
        Ok(())
    }

    #[inline]
    fn visit_enum<A>(self, data: A) -> Result<(), A::Error>
    where
        A: EnumAccess<'de>,
    {
        let ((), value) = data.variant_seed(&mut *self)?;
        value.newtype_variant_seed(self)
    }

    #[inline]
    fn visit_f64<E>(self, _value: f64) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(self.numeric_bytes)
    }

    #[inline]
    fn visit_i128<E>(self, _value: i128) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(self.numeric_bytes)
    }

    #[inline]
    fn visit_i64<E>(self, _value: i64) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(self.numeric_bytes)
    }

    #[inline]
    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(()) = map.next_key_seed(&mut *self)? {
            map.next_value_seed(&mut *self)?;
        }
        Ok(())
    }

    #[inline]
    fn visit_none<E>(self) -> Result<(), E> {
        Ok(())
    }

    #[inline]
    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(()) = seq.next_element_seed(&mut *self)? {}
        Ok(())
    }

    #[inline]
    fn visit_str<E>(self, v: &str) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(v.len())
    }

    #[inline]
    fn visit_u128<E>(self, _value: u128) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(self.numeric_bytes)
    }

    #[inline]
    fn visit_u64<E>(self, _value: u64) -> Result<(), E>
    where
        E: Error,
    {
        self.charge(self.numeric_bytes)
    }

    #[inline]
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
}

/// Report changed root config files without loading their settings into the review.
#[expect(
    clippy::pub_with_shorthand,
    reason = "rustfmt normalizes restricted visibility"
)]
pub(crate) async fn render_config_advisory(
    diff: &str,
    files: &[ChangedFile],
    workspace: Option<&PreparedWorkspace>,
) -> String {
    let paths = diff_changed_paths(diff);
    let mut advisory = String::new();
    for name in REPO_CONFIG_FILE_NAMES {
        // The local diff may be capped before this file. The full changed-file
        // list also supplies the source of a rename, including on that path.
        if !paths.iter().any(|path| path == name)
            && !files.iter().any(|file| {
                file.filename == name
                    || (file.status == "renamed" && file.previous_filename.as_deref() == Some(name))
            })
            && !diff_renames_from(diff, name)
        {
            continue;
        }
        if advisory.is_empty() {
            advisory.push_str(
                "\n\n## Repository config changed\n\nThis review used the base-branch configuration. Changes apply after merge to the base branch. If both files are present, `.auto_review.yaml` takes precedence.\n",
            );
        }
        let _written = write!(advisory, "\n- `{name}`: ");
        append_validation(&mut advisory, name, workspace).await;
        advisory.push('\n');
    }
    advisory
}

/// A tagged number may span escaped line breaks. Join across whitespace
/// following any backslash, keeping the escape bytes in the estimate.
/// No other whitespace or flow separator can be part of a number.
fn numeric_spelling_bound(yaml: &str) -> usize {
    let joined: String = yaml.split_inclusive('\\').map(str::trim_start).collect();
    joined
        .split([' ', '\t', '\r', '\n', ','])
        .filter(|token| token.bytes().any(|byte| byte.is_ascii_digit()))
        .map(str::len)
        .max()
        .unwrap_or_default()
        .max(5) // -.inf and other special values have no digits.
}

/// Append the status of one changed file without quoting parser input.
async fn append_validation(body: &mut String, name: &str, workspace: Option<&PreparedWorkspace>) {
    let Some(head) = workspace else {
        body.push_str("Strict validation unavailable without a prepared head workspace.");
        return;
    };
    let yaml = match head.head_text(name, MAX_TRUSTED_FILE_BYTES).await {
        Ok(Some(yaml)) => yaml,
        Ok(None) => {
            body.push_str("Removed at the PR head.");
            return;
        }
        Err(error) => {
            let _written = write!(body, "{error}");
            return;
        }
    };
    // A %TAG prefix can expand during event creation, before the visitor
    // can charge it. Recognize directive lines before either YAML parse.
    if yaml
        .split(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'])
        .any(|line| {
            line.trim_start_matches('\u{feff}')
                .strip_prefix("%TAG")
                .is_some_and(|tail| tail.starts_with([' ', '\t']))
        })
    {
        body.push_str("Strict validation skipped because a possible YAML %TAG directive can expand before the review limit is applied.");
        return;
    }
    // The source byte cap alone does not bound the owned tree created by
    // strict validation. Count each alias use before allocating that tree.
    let mut budget = ExpansionBudget {
        numeric_bytes: numeric_spelling_bound(&yaml),
        remaining: Some(1024 * 1024),
    };
    let checked = if yaml.contains('&') && yaml.contains('*') {
        budget
            .deserialize(serde_yaml::Deserializer::from_str(&yaml))
            .map_err(RepoConfigStrictError::Parse)
            .and_then(|()| parse_repo_config_strict(&yaml))
    } else {
        parse_repo_config_strict(&yaml)
    };
    match checked {
        Err(_) if budget.remaining.is_none() => {
            body.push_str(
                "Strict validation skipped because estimated expanded YAML exceeds the review limit.",
            );
        }
        Ok(_) => body.push_str("No strict validation problems."),
        Err(RepoConfigStrictError::Parse(error)) => {
            // Parser errors can quote supplied YAML values. Publish the location
            // and leave the full diagnostic in the local strict validator.
            body.push_str("Invalid YAML or configuration value");
            if let Some(location) = error.location() {
                let _written = write!(
                    body,
                    " at line {}, column {}",
                    location.line(),
                    location.column()
                );
            }
            let _written = write!(
                body,
                ". Run `auto-review config validate --strict {name}` for details."
            );
        }
        Err(RepoConfigStrictError::UnknownKeys(keys)) => append_unknown_keys(body, &keys),
    }
}

/// Quote unknown keys as inert Markdown within a per-file display budget.
fn append_unknown_keys(body: &mut String, keys: &[String]) {
    const KEY_MAX_BYTES: usize = 160;
    const KEYS_MAX_BYTES: usize = 1_536;
    body.push_str("Unknown keys:\n\n");
    let start = body.len();
    for key in keys {
        let prefix = char_boundary_prefix(key, KEY_MAX_BYTES);
        let suffix = if prefix.len() < key.len() {
            "\u{2026}"
        } else {
            ""
        };
        // An indented code block keeps punctuation and mentions literal. Escape
        // controls before rendering so every key stays on exactly one line.
        let line = format!("      \"{}{}\"\n", prefix.escape_debug(), suffix);
        if body.len().saturating_sub(start).saturating_add(line.len()) > KEYS_MAX_BYTES {
            body.push_str("\n  Additional unknown keys omitted. Run the strict validator locally for the complete list.\n");
            break;
        }
        body.push_str(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "a rejected integer should fail this test with the parser diagnostic"
    )]
    fn preflight_charges_wide_integers_before_strict_validation() {
        for number in ["18446744073709551616", "-9223372036854775809"] {
            let mut budget = ExpansionBudget {
                numeric_bytes: number.len(),
                remaining: Some(16 + number.len()),
            };
            budget
                .deserialize(serde_yaml::Deserializer::from_str(number))
                .expect("wide integer should fit exactly");
            assert_eq!(budget.remaining, Some(0));
        }
    }
}
