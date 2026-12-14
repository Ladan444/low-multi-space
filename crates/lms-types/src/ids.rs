//! Stable node identifiers.
//!
//! Obsidian JSON Canvas uses free-form string ids (typically 16 hex chars).
//! We therefore wrap a validated `String` instead of a `Uuid` and generate
//! compatible 16-character hex ids for new nodes.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Maximum accepted id length (defensive bound for rendering and maps).
pub const MAX_ID_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdError {
    #[error("node id must not be empty")]
    Empty,
    #[error("node id must not exceed {MAX_ID_LEN} characters")]
    TooLong,
    #[error("node id must not contain control characters")]
    ControlCharacters,
}

/// A non-empty, validated canvas node identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(String);

impl NodeId {
    /// Validate and wrap an existing id.
    pub fn new(id: impl Into<String>) -> Result<Self, IdError> {
        let id = id.into();
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(IdError::Empty);
        }
        if trimmed.len() > MAX_ID_LEN {
            return Err(IdError::TooLong);
        }
        if trimmed.chars().any(char::is_control) {
            return Err(IdError::ControlCharacters);
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Generate a 16-character hex id, matching Obsidian's own layout.
    pub fn new_random() -> Self {
        let simple = Uuid::new_v4().simple().to_string();
        let short = simple.get(..16).unwrap_or(simple.as_str());
        Self(short.to_owned())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[inline]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for NodeId {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for NodeId {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl AsRef<str> for NodeId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_ids() {
        assert_eq!(NodeId::new("  "), Err(IdError::Empty));
        assert_eq!(NodeId::new("a\0b"), Err(IdError::ControlCharacters));
        assert_eq!(
            NodeId::new("x".repeat(MAX_ID_LEN + 1)),
            Err(IdError::TooLong)
        );
    }

    #[test]
    fn random_ids_are_obsidian_sized_and_unique() {
        let a = NodeId::new_random();
        let b = NodeId::new_random();
        assert_eq!(a.as_str().len(), 16);
        assert_ne!(a, b);
        assert!(a.as_str().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn serializes_transparently() {
        let id = NodeId::new("abc123").expect("valid id");
        let json = serde_json::to_string(&id).expect("serialize");
        assert_eq!(json, "\"abc123\"");
        let parsed: NodeId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, id);
    }
}
