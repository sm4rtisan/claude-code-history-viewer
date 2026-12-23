//! Bounded history indexes. Callers account for the payload they retain.
//! A count limit also bounds metadata overhead for thousands of tiny files.

use lru::LruCache;
use std::borrow::Borrow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Concurrent cold requests for the same transcript share one build.
/// A fixed set of locks avoids a growing path registry. The LRU itself
/// is never locked during I/O or parsing.
pub(crate) struct BuildLocks([Mutex<()>; 32]);

impl BuildLocks {
    pub const fn new() -> Self {
        Self([const { Mutex::new(()) }; 32])
    }

    pub fn acquire(&self, path: &Path) -> MutexGuard<'_, ()> {
        let mut hash = DefaultHasher::new();
        path.hash(&mut hash);
        self.0[hash.finish() as usize % self.0.len()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(crate) struct IndexCache<K, V> {
    entries: LruCache<K, (V, usize)>,
    used: usize,
    budget: usize,
}

impl<K: Eq + Hash, V> IndexCache<K, V> {
    pub fn new(capacity: usize, budget: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(capacity).expect("nonzero capacity")),
            used: 0,
            budget,
        }
    }

    pub fn get<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.entries.get(key).map(|(value, _)| value)
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let (value, cost) = self.entries.pop(key)?;
        self.used -= cost;
        Some(value)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, (value, _))| (key, value))
    }

    /// Only for in-place removal. The estimate stays conservative until
    /// replacement, which recalculates the cost.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.entries.iter_mut().map(|(_, (value, _))| value)
    }

    pub fn put(&mut self, key: K, value: V, cost: usize) {
        if cost > self.budget {
            return;
        }
        if let Some((_, (_, removed))) = self.entries.push(key, (value, cost)) {
            self.used -= removed;
        }
        while self.used > self.budget - cost {
            let Some((_, (_, removed))) = self.entries.pop_lru() else {
                break;
            };
            self.used -= removed;
        }
        self.used += cost;
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }
}

/// Estimate the heap owned by a retained tree, including object
/// entries. A file with a single very large turn should miss the cache.
pub(crate) fn json_heap_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::String(s) => s.capacity(),
        Value::Array(items) => {
            items.capacity() * size_of::<Value>() + items.iter().map(json_heap_bytes).sum::<usize>()
        }
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| 2 * size_of::<(String, Value)>() + k.capacity() + json_heap_bytes(v))
            .sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_for_replacement_and_evicts_by_weight_and_recency() {
        let mut cache = IndexCache::new(2, 8);
        cache.put(1, "a", 4);
        cache.put(2, "b", 4);
        cache.put(2, "smaller", 1);
        assert_eq!(cache.used, 5);
        assert_eq!(cache.get(&1), Some(&"a"));
        cache.put(3, "c", 3);
        assert_eq!(cache.used, 7);
        assert!(cache.get(&2).is_none());
        cache.put(4, "oversized", 9);
        assert_eq!(cache.used, 7);
        cache.put(5, "big", 8);
        assert_eq!(cache.used, 8);
        assert_eq!(cache.iter().count(), 1);
        cache.clear();
        assert_eq!(cache.used, 0);
    }
}
