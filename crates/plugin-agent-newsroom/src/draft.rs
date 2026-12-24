//! A draft and the hash of its exact text.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A post before release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// Title.
    pub title: String,
    /// Body, as it would be stored.
    pub body: String,
    /// Addresses of the sources, in the order shown.
    pub sources: Vec<String>,
}

/// SHA-256 of a draft's title, body and sources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextHash(String);

impl TextHash {
    /// The hash in lower-case hex.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Draft {
    /// Whether it has a title, a body and at least one source, none blank or
    /// with a NUL character, which the database cannot store.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        let filled = |text: &str| !text.trim().is_empty() && !text.contains('\0');
        filled(&self.title)
            && filled(&self.body)
            && !self.sources.is_empty()
            && self.sources.iter().all(|s| filled(s))
    }

    /// The hash of exactly this text. A fact-check and a release name it.
    #[must_use]
    pub fn text_hash(&self) -> TextHash {
        let mut hasher = Sha256::new();
        // Each part is preceded by its length, so that text moved from one
        // part to the next gives another hash.
        let mut part = |text: &str| {
            hasher.update((text.len() as u64).to_be_bytes());
            hasher.update(text.as_bytes());
        };
        part(&self.title);
        part(&self.body);
        for source in &self.sources {
            part(source);
        }
        TextHash(hex::encode(hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(title: &str, body: &str, sources: &[&str]) -> TextHash {
        Draft {
            title: title.into(),
            body: body.into(),
            sources: sources.iter().map(|s| (*s).into()).collect(),
        }
        .text_hash()
    }

    #[test]
    fn every_part_counts() {
        let base = draft("ab", "c", &["x", "y"]);
        assert_eq!(base, draft("ab", "c", &["x", "y"]));
        for other in [
            draft("a", "bc", &["x", "y"]),
            draft("ab", "c ", &["x", "y"]),
            draft("ab", "c", &["y", "x"]),
            draft("ab", "c", &["xy"]),
            draft("ab", "c", &["x"]),
        ] {
            assert_ne!(base, other);
        }
    }
}
