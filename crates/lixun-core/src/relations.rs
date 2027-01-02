use regex::Regex;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::LazyLock;

/// How the returned document is connected to the selected item.
#[derive(Clone, Copy, Eq, Debug, PartialEq, Serialize, Deserialize)]
pub enum RelationReason {
    ExactCopy,
    PossibleVersion,
    Parent,
    Child,
    ParentOfCopy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelatedItem {
    pub hit: crate::Hit,
    pub reason: RelationReason,
    pub can_compare: bool,
}

/// Optional exact-match keys supplied by a source when indexing a document.
#[derive(Default, Clone, Debug, Eq, PartialEq)]
pub struct RelationKeys {
    /// Stable, namespaced identifier shared by sources that index the same item.
    pub identity: Option<String>,
    /// The containing item's identity, in the same namespace.
    pub parent: Option<String>,
    /// BLAKE3 of the original bytes, independent of text extraction.
    pub digest: Option<String>,
    /// A filename including its extension, with explicit revision markers removed.
    pub family: Option<String>,
}

impl RelationKeys {
    /// Hash at most the expected size. A short read cannot identify the item.
    pub fn read_digest(reader: impl Read, size: u64) -> Option<String> {
        if size == 0 {
            return None;
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(reader.take(size)).ok()?;
        (hasher.count() == size).then(|| hasher.finalize().to_hex().to_string())
    }

    pub fn content_digest(bytes: &[u8]) -> Option<String> {
        (!bytes.is_empty()).then(|| blake3::hash(bytes).to_hex().to_string())
    }

    /// Keep ordinary numbers, dates and trailing words intact. Only a small
    /// parenthesized counter or an explicit copy/version marker is removable.
    pub fn filename_family(name: &str) -> Option<String> {
        static SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"[ ._-]+(?:(?:v|ver|version|rev|revision)[ ._-]?[0-9]+(?:\.[0-9]+)*|copy|\(copy\)|\([1-9][0-9]?\))\z",
            )
            .expect("valid revision suffix")
        });
        let lower = name.to_lowercase();
        let (mut stem, ext) = lower.rsplit_once('.')?;
        if ext.is_empty() || name.contains('/') || name.chars().any(char::is_control) {
            return None;
        }
        while let Some(suffix) = SUFFIX.find(stem) {
            stem = &stem[..suffix.start()];
        }
        stem.chars()
            .any(char::is_alphanumeric)
            .then(|| format!("{stem}.{ext}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_requires_complete_nonempty_content() {
        let payload = vec![42; 130_000];
        let expected = RelationKeys::content_digest(&payload);
        assert!(expected.is_some());
        assert_eq!(
            RelationKeys::read_digest(payload.as_slice(), 130_000),
            expected
        );
        assert_eq!(RelationKeys::read_digest(payload.as_slice(), 130_001), None);
        assert_eq!(RelationKeys::read_digest(&[][..], 0), None);
        assert_eq!(RelationKeys::content_digest(&[]), None);
    }

    #[test]
    fn family_matches_explicit_versions_and_copies() {
        for name in [
            "Plan.PDF",
            "Plan_v1.2.pdf",
            "Plan-rev3.pdf",
            "PLAN version 2.pdf",
            "Plan - Copy (2).pdf",
            "Plan (copy).pdf",
            "plan (1).pdf",
        ] {
            assert_eq!(
                RelationKeys::filename_family(name).as_deref(),
                Some("plan.pdf"),
                "{name}"
            );
        }
    }

    #[test]
    fn family_preserves_numbers_dates_and_extensions() {
        for name in [
            "plan 2.pdf",
            "plan-2025.pdf",
            "plan (2026).pdf",
            "plan3.pdf",
            "planv3.pdf",
            "plan.csv",
            "план 2026.pdf",
        ] {
            assert_eq!(RelationKeys::filename_family(name).as_deref(), Some(name));
        }
        for name in ["", "attachment-0", ".hidden", "plan.", "path/plan.pdf"] {
            assert_eq!(RelationKeys::filename_family(name), None);
        }
    }
}
