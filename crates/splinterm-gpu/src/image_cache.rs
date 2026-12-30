//! Bounded LRU texture cache for terminal images and dirty-tracked overlays.
//!
//! Pure CPU data structure with zero GPU dependencies so byte budgets, entry
//! caps, recency ordering, and eviction behavior are deterministically
//! unit-tested without a GPU device.

use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
};

use thiserror::Error;

/// Default hard memory cap for cached terminal image textures (64 MiB).
pub const DEFAULT_IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Default hard entry cap for cached terminal image textures.
pub const DEFAULT_IMAGE_CACHE_MAX_ENTRIES: usize = 256;
/// Default hard memory cap for dirty-tracked CPU-painted chrome/overlay textures (32 MiB).
pub const DEFAULT_OVERLAY_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Default hard entry cap for dirty-tracked chrome/overlay textures.
pub const DEFAULT_OVERLAY_CACHE_MAX_ENTRIES: usize = 64;

/// Hard memory and entry limits for a [`BoundedLruCache`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LruBudget {
    /// Maximum aggregate GPU memory in bytes across all resident entries.
    pub max_bytes: usize,
    /// Maximum number of resident entries.
    pub max_entries: usize,
}

impl LruBudget {
    /// Default bounded budget for Kitty/Sixel terminal images.
    #[must_use]
    pub const fn default_images() -> Self {
        Self {
            max_bytes: DEFAULT_IMAGE_CACHE_MAX_BYTES,
            max_entries: DEFAULT_IMAGE_CACHE_MAX_ENTRIES,
        }
    }

    /// Default bounded budget for dirty-tracked CPU-painted chrome/overlay layers.
    #[must_use]
    pub const fn default_overlays() -> Self {
        Self {
            max_bytes: DEFAULT_OVERLAY_CACHE_MAX_BYTES,
            max_entries: DEFAULT_OVERLAY_CACHE_MAX_ENTRIES,
        }
    }
}

/// Errors returned by [`BoundedLruCache`].
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CacheError {
    /// The configured budget had zero bytes or zero max entries.
    #[error("cache budget must allow at least one entry and non-zero bytes")]
    ZeroBudget,

    /// A single entry exceeded the entire cache byte budget.
    #[error("cache entry size {requested_bytes} bytes exceeds hard budget {max_bytes} bytes")]
    EntryExceedsBudget {
        /// Requested entry byte footprint.
        requested_bytes: usize,
        /// Hard cache byte cap.
        max_bytes: usize,
    },
}

#[derive(Debug)]
struct CacheSlot<V> {
    value: V,
    bytes: usize,
    last_used: u64,
}

/// Deterministic bounded LRU cache enforcing both a hard byte cap and a hard
/// entry count cap.
#[derive(Debug)]
pub struct BoundedLruCache<K, V> {
    budget: LruBudget,
    entries: HashMap<K, CacheSlot<V>>,
    lru_order: BTreeMap<u64, K>,
    total_bytes: usize,
    next_tick: u64,
    eviction_count: u64,
}

impl<K: Eq + Hash + Clone, V> BoundedLruCache<K, V> {
    /// Constructs a new empty cache with the given hard `budget`.
    ///
    /// # Errors
    /// Returns [`CacheError::ZeroBudget`] if `max_bytes == 0` or `max_entries == 0`.
    pub fn new(budget: LruBudget) -> Result<Self, CacheError> {
        if budget.max_bytes == 0 || budget.max_entries == 0 {
            return Err(CacheError::ZeroBudget);
        }
        Ok(Self {
            budget,
            entries: HashMap::new(),
            lru_order: BTreeMap::new(),
            total_bytes: 0,
            next_tick: 1,
            eviction_count: 0,
        })
    }

    /// Number of resident entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the cache has no resident entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total byte footprint of all resident entries.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Configured hard byte cap.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.budget.max_bytes
    }

    /// Configured hard entry cap.
    #[must_use]
    pub const fn max_entries(&self) -> usize {
        self.budget.max_entries
    }

    /// Total number of entries evicted to satisfy memory or entry caps.
    #[must_use]
    pub const fn eviction_count(&self) -> u64 {
        self.eviction_count
    }

    /// Returns `true` if `key` is resident (does not update recency).
    #[must_use]
    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Borrows a resident entry without updating recency order.
    #[must_use]
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|slot| &slot.value)
    }

    /// Borrows a resident entry and marks it most-recently used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let tick = self.allocate_tick();
        if let Some(slot) = self.entries.get_mut(key) {
            self.lru_order.remove(&slot.last_used);
            slot.last_used = tick;
            self.lru_order.insert(tick, key.clone());
            Some(&slot.value)
        } else {
            None
        }
    }

    /// Inserts or replaces `key` with `value` consuming `bytes`, evicting
    /// least-recently-used entries until both hard caps are satisfied.
    ///
    /// Returns all evicted `(key, value)` pairs (excluding a replaced entry
    /// with the same key, which is dropped).
    ///
    /// # Errors
    /// Returns [`CacheError::EntryExceedsBudget`] without mutating the cache if
    /// `bytes > self.max_bytes()`.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> Result<Vec<(K, V)>, CacheError> {
        if bytes > self.budget.max_bytes {
            return Err(CacheError::EntryExceedsBudget {
                requested_bytes: bytes,
                max_bytes: self.budget.max_bytes,
            });
        }

        if let Some(previous) = self.entries.remove(&key) {
            self.lru_order.remove(&previous.last_used);
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }

        let mut evicted = Vec::new();
        while !self.entries.is_empty()
            && (self.total_bytes.saturating_add(bytes) > self.budget.max_bytes
                || self.entries.len() >= self.budget.max_entries)
        {
            let Some((&oldest_tick, _)) = self.lru_order.iter().next() else {
                break;
            };
            let Some(oldest_key) = self.lru_order.remove(&oldest_tick) else {
                break;
            };
            if let Some(oldest_slot) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(oldest_slot.bytes);
                self.eviction_count = self.eviction_count.saturating_add(1);
                evicted.push((oldest_key, oldest_slot.value));
            }
        }

        let tick = self.allocate_tick();
        self.lru_order.insert(tick, key.clone());
        self.entries.insert(
            key,
            CacheSlot {
                value,
                bytes,
                last_used: tick,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        Ok(evicted)
    }

    /// Removes a specific entry from the cache.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let slot = self.entries.remove(key)?;
        self.lru_order.remove(&slot.last_used);
        self.total_bytes = self.total_bytes.saturating_sub(slot.bytes);
        Some(slot.value)
    }

    /// Retains only entries satisfying `keep`, returning removed `(key, value)` pairs.
    pub fn retain<F>(&mut self, mut keep: F) -> Vec<(K, V)>
    where
        F: FnMut(&K, &V) -> bool,
    {
        let remove_keys: Vec<K> = self
            .entries
            .iter()
            .filter(|&(key, slot)| !keep(key, &slot.value))
            .map(|(key, _)| key.clone())
            .collect();
        let mut removed = Vec::with_capacity(remove_keys.len());
        for key in remove_keys {
            if let Some(value) = self.remove(&key) {
                removed.push((key, value));
            }
        }
        removed
    }

    /// Drops all resident entries and resets `total_bytes` to zero.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
        self.total_bytes = 0;
    }

    fn allocate_tick(&mut self) -> u64 {
        let tick = self.next_tick;
        self.next_tick = self.next_tick.saturating_add(1);
        tick
    }
}
