//! Least-recently-used cache bounded by a byte budget, for the parsed WMO and M2 assets of the buildings stage.
//!
//! A value that is evicted is parsed again the next time it is needed. The parse is deterministic, so the output does not
//! change. Only the work repeats.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// One cached value with its size and recency.
struct Slot<V> {
    /// The cached value.
    value: V,
    /// Size the caller declared for the value, in bytes.
    bytes: usize,
    /// Recency stamp: the last access, larger is newer.
    tick: u64,
}

/// LRU cache whose total declared size stays within `max_bytes`, except for the value just inserted.
pub struct ByteCache<K, V> {
    /// Byte budget of the cache.
    max_bytes: usize,
    /// Sum of the declared sizes of the cached values.
    used_bytes: usize,
    /// Monotonic counter that stamps each access.
    clock: u64,
    /// Cached values by key.
    slots: HashMap<K, Slot<V>>,
    /// Keys by recency stamp, oldest first.
    order: BTreeMap<u64, K>,
}

impl<K: Hash + Eq + Clone, V> ByteCache<K, V> {
    /// Creates an empty cache.
    ///
    /// # Arguments
    ///
    /// * `max_bytes` - Byte budget. Values are evicted, oldest first, while the total exceeds it.
    ///
    /// # Returns
    ///
    /// The empty cache.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            clock: 0,
            slots: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    /// Tells whether a key is cached, without changing its recency.
    ///
    /// # Arguments
    ///
    /// * `key` - The key to look for.
    ///
    /// # Returns
    ///
    /// True when a value is cached under `key`.
    pub fn contains(&self, key: &K) -> bool {
        self.slots.contains_key(key)
    }

    /// Returns a mutable reference to a cached value and marks it as the most recently used.
    ///
    /// # Arguments
    ///
    /// * `key` - The key to look up.
    ///
    /// # Returns
    ///
    /// The value, or `None` when the key is not cached.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.clock += 1;
        let tick = self.clock;
        let slot = self.slots.get_mut(key)?;
        self.order.remove(&slot.tick);
        slot.tick = tick;
        self.order.insert(tick, key.clone());
        Some(&mut slot.value)
    }

    /// Caches a value and evicts the least recently used values while the budget is exceeded.
    ///
    /// The inserted value is never evicted by its own insertion. A previous value under the same key is replaced.
    ///
    /// # Arguments
    ///
    /// * `key` - The key to store the value under.
    /// * `value` - The value to cache.
    /// * `bytes` - The size of the value, as the caller counts it.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "preserves public ByteCache::insert(key, value, bytes) signature"
    )]
    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some(previous) = self.slots.remove(&key) {
            self.order.remove(&previous.tick);
            self.used_bytes -= previous.bytes;
        }
        self.clock += 1;
        let tick = self.clock;
        self.used_bytes += bytes;
        self.order.insert(tick, key.clone());
        self.slots.insert(key.clone(), Slot { value, bytes, tick });
        while self.used_bytes > self.max_bytes && self.order.len() > 1 {
            let Some((oldest_tick, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if oldest_tick == tick {
                self.order.insert(oldest_tick, oldest_key);
                break;
            }
            if let Some(evicted) = self.slots.remove(&oldest_key) {
                self.used_bytes -= evicted.bytes;
            }
        }
    }

    /// Returns the total declared size of the cached values.
    ///
    /// # Returns
    ///
    /// The sum of the sizes passed to [`ByteCache::insert`] for the values still cached.
    #[must_use]
    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_cache_evicts_lru_keeps_newest_and_updates_in_place() {
        let mut cache = ByteCache::new(10);
        cache.insert("a", 1_u32, 6);
        cache.insert("b", 2_u32, 4);
        assert_eq!(cache.used_bytes(), 10);
        assert!(cache.contains(&"a"));
        assert_eq!(cache.get_mut(&"a").copied(), Some(1));
        assert_eq!(cache.get_mut(&"missing"), None);

        // Inserting "c" (size 4) evicts "b" (oldest after touching "a").
        cache.insert("c", 3_u32, 4);
        assert!(cache.contains(&"a"));
        assert!(!cache.contains(&"b"));
        assert!(cache.contains(&"c"));
        assert_eq!(cache.used_bytes(), 10);

        // Replacing "a" adjusts used_bytes; oversized single entry stays alone.
        cache.insert("a", 10_u32, 2);
        assert_eq!(cache.used_bytes(), 6);
        cache.insert("huge", 99_u32, 50);
        assert!(cache.contains(&"huge"));
        assert!(!cache.contains(&"a"));
        assert!(!cache.contains(&"c"));
        assert_eq!(cache.used_bytes(), 50);
    }
}
