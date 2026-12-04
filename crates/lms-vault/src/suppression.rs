//! Loop guard registry for internal file writes.
//!
//! Before an internal write is renamed into place, the `blake3` hash of its
//! content is registered here. When the vault watcher (Phase 2) receives an
//! event it hashes the new content and calls [`WriteSuppressionRegistry::consume`];
//! a hit means the change originated from this process and must not re-trigger
//! workflows.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use blake3::Hash;

pub type ContentHash = [u8; 32];

#[derive(Debug)]
struct Entry {
    registered_at: Instant,
}

/// Thread-safe, time-limited registry of internally written content hashes.
#[derive(Debug)]
pub struct WriteSuppressionRegistry {
    ttl: Duration,
    entries: Mutex<HashMap<ContentHash, Entry>>,
}

impl Default for WriteSuppressionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteSuppressionRegistry {
    /// Default time-to-live for suppression entries.
    pub const DEFAULT_TTL: Duration = Duration::from_secs(15);

    pub fn new() -> Self {
        Self::with_ttl(Self::DEFAULT_TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Hash content and remember it as internal.
    pub fn register(&self, content: &[u8]) -> ContentHash {
        let hash = *blake3::hash(content).as_bytes();
        self.register_hash(hash);
        hash
    }

    /// Register an already computed hash.
    pub fn register_hash(&self, hash: ContentHash) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.insert(
            hash,
            Entry {
                registered_at: Instant::now(),
            },
        );
    }

    /// Consume a hash: returns `true` exactly once for a fresh internal write.
    pub fn consume(&self, hash: ContentHash) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match entries.remove(&hash) {
            Some(entry) if entry.registered_at.elapsed() <= self.ttl => true,
            Some(_expired) => false,
            None => false,
        }
    }

    /// Hash and check whether content was written internally, without
    /// consuming the registry entry (watchers may see several events).
    pub fn contains_content(&self, content: &[u8]) -> bool {
        self.contains(*blake3::hash(content).as_bytes())
    }

    pub fn contains(&self, hash: ContentHash) -> bool {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries
            .get(&hash)
            .is_some_and(|entry| entry.registered_at.elapsed() <= self.ttl)
    }

    /// Hash content and consume it in one step (watcher entry point).
    pub fn consume_content(&self, content: &[u8]) -> bool {
        self.consume(*blake3::hash(content).as_bytes())
    }

    /// Drop expired entries; call periodically from the watcher thread.
    pub fn prune(&self) -> usize {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ttl = self.ttl;
        let before = entries.len();
        entries.retain(|_, entry| entry.registered_at.elapsed() <= ttl);
        before - entries.len()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Compute the canonical content hash used by the guard.
pub fn content_hash(content: &[u8]) -> ContentHash {
    *blake3::hash(content).as_bytes()
}

/// Convenience wrapper used by call sites that already hold a [`Hash`].
pub fn hash_to_bytes(hash: Hash) -> ContentHash {
    *hash.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumes_only_once() {
        let registry = WriteSuppressionRegistry::new();
        let hash = registry.register(b"# note");
        assert!(registry.consume(hash));
        assert!(!registry.consume(hash));
        assert!(registry.is_empty());
    }

    #[test]
    fn consume_content_hashes_input() {
        let registry = WriteSuppressionRegistry::new();
        registry.register(b"internal payload");
        assert!(registry.consume_content(b"internal payload"));
        assert!(!registry.consume_content(b"external payload"));
    }

    #[test]
    fn prune_drops_expired_entries() {
        let registry = WriteSuppressionRegistry::with_ttl(Duration::from_millis(1));
        let hash = registry.register(b"stale");
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(registry.prune(), 1);
        assert!(!registry.consume(hash));
        assert!(registry.is_empty());
    }

    #[test]
    fn content_hash_matches_blake3() {
        let expected = *blake3::hash(b"abc").as_bytes();
        assert_eq!(content_hash(b"abc"), expected);
        assert_eq!(hash_to_bytes(blake3::hash(b"abc")), expected);
    }
}
