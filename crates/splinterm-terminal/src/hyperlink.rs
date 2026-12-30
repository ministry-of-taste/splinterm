//! Bounded, refcounted/evicting OSC 8 explicit hyperlink storage.
//!
//! All URI and `id=` parameter payloads are treated strictly as untrusted
//! display/metadata strings: byte lengths are hard-capped, control characters
//! are rejected, and total table capacity is bounded so hostile output cannot
//! exhaust memory.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    marker::PhantomData,
    num::NonZeroU32,
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{SeqAccess, Visitor},
};

/// Maximum live entries retained in one terminal's hyperlink table.
pub const OSC8_MAX_ENTRIES: usize = 1_024;

/// Maximum UTF-8 byte length of a single OSC 8 URI.
pub const OSC8_MAX_URI_BYTES: usize = 2_048;

/// Maximum UTF-8 byte length of the optional `id=` parameter value.
pub const OSC8_MAX_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of the raw OSC 8 parameter segment.
pub const OSC8_MAX_PARAMS_BYTES: usize = 512;

/// Restored monotonic hyperlink IDs leave headroom to avoid wrap/exhaustion.
pub(crate) const HYPERLINK_ID_HEADROOM: u32 = u32::MAX / 2;

/// Opaque non-zero identifier for an interned OSC 8 hyperlink.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct HyperlinkId(NonZeroU32);

impl HyperlinkId {
    /// Constructs a hyperlink identifier from a non-zero integer.
    #[must_use]
    pub const fn new(value: NonZeroU32) -> Self {
        Self(value)
    }

    /// Returns the underlying non-zero integer value.
    #[must_use]
    pub const fn value(self) -> u32 {
        self.0.get()
    }
}

/// Untrusted OSC 8 hyperlink metadata attached to terminal cells.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hyperlink {
    /// Optional explicit grouping identifier (`id=...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Untrusted target URI string.
    pub uri: String,
}

impl Hyperlink {
    pub(crate) fn is_valid(&self) -> bool {
        validate_uri(&self.uri)
            && self
                .id
                .as_deref()
                .is_none_or(|id| !id.is_empty() && validate_id(id))
    }
}

/// Parsed action of an OSC 8 sequence (`8;params;uri`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Osc8Action {
    /// Close the active hyperlink (`8;;` or `8;params;`).
    Close,
    /// Open (or switch to) a validated hyperlink.
    Open(Hyperlink),
    /// Malformed, oversized, or control-character-bearing OSC 8 payload.
    Invalid,
}

/// Parses the payload after `8;` into an [`Osc8Action`].
#[must_use]
pub(crate) fn parse_osc8(data: &str) -> Osc8Action {
    let Some((params, uri)) = data.split_once(';') else {
        return Osc8Action::Invalid;
    };
    if params.len() > OSC8_MAX_PARAMS_BYTES {
        return Osc8Action::Invalid;
    }
    if uri.is_empty() {
        return Osc8Action::Close;
    }
    if !validate_uri(uri) {
        return Osc8Action::Invalid;
    }
    let mut id: Option<String> = None;
    if !params.is_empty() {
        for pair in params.split(':') {
            if pair.is_empty() {
                continue;
            }
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key == "id" {
                if value.is_empty() {
                    id = None;
                } else if validate_id(value) {
                    id = Some(value.to_owned());
                } else {
                    return Osc8Action::Invalid;
                }
            }
        }
    }
    Osc8Action::Open(Hyperlink {
        id,
        uri: uri.to_owned(),
    })
}

fn validate_uri(uri: &str) -> bool {
    !uri.is_empty()
        && uri.len() <= OSC8_MAX_URI_BYTES
        && !uri.trim().is_empty()
        && !uri.chars().any(is_disallowed_control)
}

fn validate_id(id: &str) -> bool {
    id.len() <= OSC8_MAX_ID_BYTES && !id.chars().any(is_disallowed_control)
}

pub(crate) fn is_disallowed_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Run-length encoded hyperlink span used for compact row checkpointing.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HyperlinkRun {
    pub(crate) start: usize,
    pub(crate) len: usize,
    pub(crate) id: HyperlinkId,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct HyperlinkEntry {
    id: HyperlinkId,
    link: Hyperlink,
    refcount: u64,
    last_used: u64,
}

/// Bounded, deduplicating, refcounted and LRU-evicting OSC 8 hyperlink table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HyperlinkTable {
    entries: BTreeMap<HyperlinkId, HyperlinkEntry>,
    by_key: HashMap<Hyperlink, HyperlinkId>,
    next_id: u32,
    clock: u64,
    max_entries: usize,
}

impl Default for HyperlinkTable {
    fn default() -> Self {
        Self::new(OSC8_MAX_ENTRIES)
    }
}

impl HyperlinkTable {
    #[must_use]
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            by_key: HashMap::new(),
            next_id: 1,
            clock: 1,
            max_entries: max_entries.clamp(1, OSC8_MAX_ENTRIES),
        }
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub(crate) const fn next_id(&self) -> u32 {
        self.next_id
    }

    /// Continues allocating monotonic hyperlink IDs across a terminal reset
    /// (`RIS`) so post-reset links never collide with retained pre-reset links.
    pub(crate) fn continue_id_namespace(&mut self, next_id: u32) {
        self.next_id = next_id.max(1);
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub(crate) fn is_full(&self) -> bool {
        self.entries.len() >= self.max_entries
    }

    #[must_use]
    pub(crate) fn contains(&self, id: HyperlinkId) -> bool {
        self.entries.contains_key(&id)
    }

    #[must_use]
    pub(crate) fn get(&self, id: HyperlinkId) -> Option<&Hyperlink> {
        self.entries.get(&id).map(|entry| &entry.link)
    }

    /// Looks up an existing identical hyperlink, refreshing its recency stamp.
    pub(crate) fn lookup_and_touch(&mut self, link: &Hyperlink) -> Option<HyperlinkId> {
        let id = *self.by_key.get(link)?;
        if self.entries.contains_key(&id) {
            let stamp = self.next_clock();
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.last_used = stamp;
            }
            return Some(id);
        }
        None
    }

    /// Increments the tracked cell reference count for `id`.
    pub(crate) fn add_cell_ref(&mut self, id: HyperlinkId) {
        if self.entries.contains_key(&id) {
            let stamp = self.next_clock();
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.refcount = entry.refcount.saturating_add(1);
                entry.last_used = stamp;
            }
        }
    }

    /// Decrements the tracked cell reference count for `id`.
    pub(crate) fn release_cell_ref(&mut self, id: HyperlinkId) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.refcount = entry.refcount.saturating_sub(1);
        }
    }

    /// Drops an unreferenced entry immediately (e.g., an active hyperlink that
    /// was closed or replaced before any cell was ever printed with it).
    pub(crate) fn drop_if_unreferenced(&mut self, id: HyperlinkId) {
        let is_unreferenced = self
            .entries
            .get(&id)
            .is_some_and(|entry| entry.refcount == 0);
        if is_unreferenced {
            self.remove_entry(id);
        }
    }

    /// Interns `link`, returning an existing ID if present or allocating a new
    /// one (reclaiming unreferenced entries or evicting the LRU entry if full).
    pub(crate) fn intern(
        &mut self,
        link: Hyperlink,
        protected: Option<HyperlinkId>,
    ) -> Option<HyperlinkId> {
        if !link.is_valid() {
            return None;
        }
        if let Some(existing) = self.lookup_and_touch(&link) {
            return Some(existing);
        }
        if self.entries.len() >= self.max_entries {
            self.reclaim_zero_refcount(protected);
        }
        if self.entries.len() >= self.max_entries {
            self.evict_lru(protected);
        }
        if self.entries.len() >= self.max_entries {
            return None;
        }
        let id = self.allocate_id()?;
        let last_used = self.next_clock();
        self.by_key.insert(link.clone(), id);
        self.entries.insert(
            id,
            HyperlinkEntry {
                id,
                link,
                refcount: 0,
                last_used,
            },
        );
        Some(id)
    }

    /// Updates exact reference counts from a full grid scan and removes every
    /// entry with zero cell references (other than `active`).
    pub(crate) fn reconcile_counts(
        &mut self,
        counts: &HashMap<HyperlinkId, u64>,
        active: Option<HyperlinkId>,
    ) {
        let mut stale = Vec::new();
        for (&id, entry) in &mut self.entries {
            let live = counts.get(&id).copied().unwrap_or(0);
            entry.refcount = live;
            if live == 0 && active != Some(id) {
                stale.push(id);
            }
        }
        for id in stale {
            self.remove_entry(id);
        }
    }

    /// Returns a cloned table pruned to only entries referenced by `counts` or `active`.
    #[must_use]
    pub(crate) fn checkpoint_pruned(
        &self,
        counts: &HashMap<HyperlinkId, u64>,
        active: Option<HyperlinkId>,
    ) -> Self {
        let mut pruned = self.clone();
        pruned.reconcile_counts(counts, active);
        pruned
    }

    pub(crate) fn validate_and_rebuild_checkpoint(&mut self, active: Option<HyperlinkId>) -> bool {
        if self.max_entries == 0
            || self.max_entries > OSC8_MAX_ENTRIES
            || self.entries.len() > self.max_entries
            || self.next_id == 0
            || self.next_id > HYPERLINK_ID_HEADROOM
            || self.clock == 0
            || self.clock > crate::grid::CHECKPOINT_COUNTER_HEADROOM
        {
            return false;
        }
        if active.is_some_and(|id| !self.entries.contains_key(&id)) {
            return false;
        }
        let mut by_key = HashMap::with_capacity(self.entries.len());
        let mut seen_ids = HashSet::with_capacity(self.entries.len());
        for (&key_id, entry) in &self.entries {
            if entry.id != key_id
                || entry.id.value() >= self.next_id
                || entry.last_used == 0
                || entry.last_used >= self.clock
                || !entry.link.is_valid()
                || !seen_ids.insert(entry.id)
                || by_key.insert(entry.link.clone(), entry.id).is_some()
            {
                return false;
            }
        }
        self.by_key = by_key;
        true
    }

    fn reclaim_zero_refcount(&mut self, protected: Option<HyperlinkId>) {
        let removable: Vec<HyperlinkId> = self
            .entries
            .iter()
            .filter_map(|(&id, entry)| (entry.refcount == 0 && protected != Some(id)).then_some(id))
            .collect();
        for id in removable {
            self.remove_entry(id);
        }
    }

    fn evict_lru(&mut self, protected: Option<HyperlinkId>) {
        let victim = self
            .entries
            .iter()
            .filter(|&(&id, _)| protected != Some(id))
            .min_by_key(|(_, entry)| (entry.last_used, entry.id))
            .map(|(&id, _)| id);
        if let Some(id) = victim {
            self.remove_entry(id);
        }
    }

    fn remove_entry(&mut self, id: HyperlinkId) {
        if let Some(entry) = self.entries.remove(&id) {
            self.by_key.remove(&entry.link);
        }
    }

    fn allocate_id(&mut self) -> Option<HyperlinkId> {
        let raw = NonZeroU32::new(self.next_id)?;
        let next = self.next_id.checked_add(1)?;
        self.next_id = next;
        Some(HyperlinkId(raw))
    }

    fn next_clock(&mut self) -> u64 {
        let current = self.clock;
        self.clock = self.clock.saturating_add(1);
        current
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HyperlinkTableCheckpoint {
    #[serde(deserialize_with = "deserialize_hyperlink_entries")]
    entries: Vec<HyperlinkEntry>,
    next_id: u32,
    clock: u64,
    max_entries: usize,
}

impl Serialize for HyperlinkTable {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let checkpoint = HyperlinkTableCheckpoint {
            entries: self.entries.values().cloned().collect(),
            next_id: self.next_id,
            clock: self.clock,
            max_entries: self.max_entries,
        };
        checkpoint.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HyperlinkTable {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let checkpoint = HyperlinkTableCheckpoint::deserialize(deserializer)?;
        let mut entries = BTreeMap::new();
        let mut previous_id = None;
        for entry in checkpoint.entries {
            if previous_id.is_some_and(|prev| prev >= entry.id) {
                return Err(serde::de::Error::custom(
                    "hyperlink checkpoint entries must be strictly ordered",
                ));
            }
            previous_id = Some(entry.id);
            entries.insert(entry.id, entry);
        }
        Ok(Self {
            entries,
            by_key: HashMap::new(),
            next_id: checkpoint.next_id,
            clock: checkpoint.clock,
            max_entries: checkpoint.max_entries,
        })
    }
}

fn deserialize_hyperlink_entries<'de, D>(deserializer: D) -> Result<Vec<HyperlinkEntry>, D::Error>
where
    D: Deserializer<'de>,
{
    struct EntriesVisitor(PhantomData<HyperlinkEntry>);

    impl<'de> Visitor<'de> for EntriesVisitor {
        type Value = Vec<HyperlinkEntry>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {OSC8_MAX_ENTRIES} hyperlink entries")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            if sequence
                .size_hint()
                .is_some_and(|length| length > OSC8_MAX_ENTRIES)
            {
                return Err(serde::de::Error::custom(
                    "hyperlink entries exceed checkpoint bound",
                ));
            }
            let mut entries =
                Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(OSC8_MAX_ENTRIES));
            while let Some(entry) = sequence.next_element()? {
                if entries.len() == OSC8_MAX_ENTRIES {
                    return Err(serde::de::Error::custom(
                        "hyperlink entries exceed checkpoint bound",
                    ));
                }
                entries.push(entry);
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_seq(EntriesVisitor(PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_parser_handles_open_close_params_and_rejects_hostile_inputs() {
        assert_eq!(parse_osc8(";"), Osc8Action::Close);
        assert_eq!(parse_osc8("id=foo;"), Osc8Action::Close);
        assert_eq!(
            parse_osc8("id=abc:ignored=1;https://example.com/path?a=1"),
            Osc8Action::Open(Hyperlink {
                id: Some("abc".to_owned()),
                uri: "https://example.com/path?a=1".to_owned(),
            })
        );
        assert_eq!(
            parse_osc8(";https://example.com"),
            Osc8Action::Open(Hyperlink {
                id: None,
                uri: "https://example.com".to_owned(),
            })
        );

        // Missing delimiter, oversized URI/id/params, control characters, BiDi overrides.
        assert_eq!(parse_osc8("no-semicolon"), Osc8Action::Invalid);
        assert_eq!(parse_osc8(";   "), Osc8Action::Invalid);
        assert_eq!(
            parse_osc8(&format!(";{}", "a".repeat(OSC8_MAX_URI_BYTES + 1))),
            Osc8Action::Invalid
        );
        assert_eq!(
            parse_osc8(&format!(
                "id={};https://a",
                "x".repeat(OSC8_MAX_ID_BYTES + 1)
            )),
            Osc8Action::Invalid
        );
        assert_eq!(
            parse_osc8(&format!(
                "{};https://a",
                "k=v:".repeat(OSC8_MAX_PARAMS_BYTES)
            )),
            Osc8Action::Invalid
        );
        assert_eq!(parse_osc8(";https://a\u{0085}b"), Osc8Action::Invalid);
        assert_eq!(parse_osc8(";https://a\u{202e}b"), Osc8Action::Invalid);
        assert_eq!(parse_osc8("id=bad\u{009b};https://a"), Osc8Action::Invalid);
    }

    #[test]
    fn table_deduplicates_reclaims_unreferenced_and_evicts_lru() {
        let mut table = HyperlinkTable::new(2);
        let first = table
            .intern(
                Hyperlink {
                    id: None,
                    uri: "https://one.example".to_owned(),
                },
                None,
            )
            .unwrap();
        let dup = table
            .intern(
                Hyperlink {
                    id: None,
                    uri: "https://one.example".to_owned(),
                },
                None,
            )
            .unwrap();
        assert_eq!(first, dup);
        table.add_cell_ref(first);

        let second = table
            .intern(
                Hyperlink {
                    id: Some("k".to_owned()),
                    uri: "https://two.example".to_owned(),
                },
                None,
            )
            .unwrap();
        table.add_cell_ref(second);

        // Touch first so second becomes LRU.
        let _ = table.lookup_and_touch(&Hyperlink {
            id: None,
            uri: "https://one.example".to_owned(),
        });

        let third = table
            .intern(
                Hyperlink {
                    id: None,
                    uri: "https://three.example".to_owned(),
                },
                None,
            )
            .unwrap();
        assert_eq!(table.len(), 2);
        assert!(table.contains(first));
        assert!(!table.contains(second));
        assert!(table.contains(third));
    }
}
