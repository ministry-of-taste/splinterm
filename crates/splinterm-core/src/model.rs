use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    Axis, FloatingRect, FloatingSplint, LayoutNode, MAX_FLOATING_SPLINTS_PER_DOJO,
    MAX_LAYOUT_DEPTH, MAX_SPLINTS_PER_DOJO, PersistenceError, RotateDirection, Splint, SplintId,
    SplintState, SplitRatio, SplitSide, TopologyDocument,
};

const MAX_NAME_BYTES: usize = 128;

/// The collision-resistant name a graphical launch gives a Lair the user did
/// not name, from a timestamp in nanoseconds and the launching process ID.
#[must_use]
pub fn generated_lair_name(stamp_nanos: u128, process_id: u32) -> String {
    format!("terminal-{stamp_nanos}-{process_id}")
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TopologyRevision(pub(crate) u64);

impl TopologyRevision {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LairId(Uuid);

impl LairId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    #[must_use]
    pub(crate) const fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }
}

impl Default for LairId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for LairId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for LairId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DojoId(Uuid);

impl DojoId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    #[must_use]
    pub(crate) const fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }
}

impl Default for DojoId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for DojoId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for DojoId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

/// One persistent terminal layout within a Lair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dojo {
    pub id: DojoId,
    pub name: String,
    /// Daemon-persisted convenience hint; connected clients keep actual focus locally.
    pub default_focus: SplintId,
    pub root: LayoutNode,
}

impl Dojo {
    #[must_use]
    pub fn with_shell(name: impl Into<String>, cwd: PathBuf) -> Self {
        let splint = Splint::shell(cwd);
        Self {
            id: DojoId::new(),
            name: name.into(),
            default_focus: splint.id,
            root: LayoutNode::Leaf(splint),
        }
    }
}

/// In-memory lifetime policy for a Lair.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LairLifetime {
    #[default]
    Persistent,
    Transient,
}

impl LairLifetime {
    #[must_use]
    pub const fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent)
    }
}

/// Durable retention policy for a persistent Lair recipe.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LairRetention {
    /// Ordinary work whose exited panes a Window may close.
    #[default]
    Disposable,
    /// A saved layout that retains exited panes.
    Saved,
    /// A pinned layout that retains exited panes.
    Pinned,
}

impl LairRetention {
    #[must_use]
    pub const fn is_protected(self) -> bool {
        matches!(self, Self::Saved | Self::Pinned)
    }
}

/// A named session containing Dojos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lair {
    pub id: LairId,
    pub name: String,
    #[serde(default, skip_serializing_if = "LairLifetime::is_persistent")]
    pub lifetime: LairLifetime,
    #[serde(default)]
    pub retention: LairRetention,
    /// Bounded, presentation-only origin label retained independently of its source file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    pub dojos: Vec<Dojo>,
}

impl Lair {
    #[must_use]
    pub fn new(name: impl Into<String>, cwd: PathBuf) -> Self {
        Self::with_lifetime(name, cwd, LairLifetime::Persistent)
    }

    #[must_use]
    pub fn transient(name: impl Into<String>, cwd: PathBuf) -> Self {
        Self::with_lifetime(name, cwd, LairLifetime::Transient)
    }

    fn with_lifetime(name: impl Into<String>, cwd: PathBuf, lifetime: LairLifetime) -> Self {
        Self {
            id: LairId::new(),
            name: name.into(),
            lifetime,
            retention: LairRetention::Disposable,
            provenance: None,
            dojos: vec![Dojo::with_shell("Dojo 1", cwd)],
        }
    }

    /// Returns the next implicit Dojo name without reusing numeric gaps.
    ///
    /// # Errors
    ///
    /// Returns [`TopologyError::DefaultDojoNameExhausted`] when the highest
    /// canonical numbered name is `Dojo 18446744073709551615`.
    pub fn next_default_dojo_name(&self) -> Result<String, TopologyError> {
        let highest = self
            .dojos
            .iter()
            .filter_map(|dojo| {
                let suffix = dojo.name.strip_prefix("Dojo ")?;
                let number = suffix.parse::<u64>().ok()?;
                (number > 0 && suffix == number.to_string()).then_some(number)
            })
            .max()
            .unwrap_or(0);
        let next = highest
            .checked_add(1)
            .ok_or(TopologyError::DefaultDojoNameExhausted)?;
        Ok(format!("Dojo {next}"))
    }
}

/// The daemon-owned collection of live Lairs.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topology {
    pub(crate) revision: TopologyRevision,
    pub(crate) lairs: BTreeMap<LairId, Lair>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) floating: BTreeMap<DojoId, Vec<FloatingSplint>>,
}

#[allow(
    clippy::missing_errors_doc,
    reason = "transaction errors are exhaustively represented by TopologyError"
)]
impl Topology {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            revision: TopologyRevision(0),
            lairs: BTreeMap::new(),
            floating: BTreeMap::new(),
        }
    }

    /// Adds a named Lair with one initial shell Dojo.
    pub fn create_lair(
        &mut self,
        name: impl Into<String>,
        cwd: PathBuf,
    ) -> Result<&Lair, TopologyError> {
        self.create_lair_at(self.revision, name, cwd)
    }

    pub fn create_lair_at(
        &mut self,
        expected: TopologyRevision,
        name: impl Into<String>,
        cwd: PathBuf,
    ) -> Result<&Lair, TopologyError> {
        self.check_revision(expected)?;
        let name = normalized_name(&name.into())?;
        if self.lairs.values().any(|lair| lair.name == name) {
            return Err(TopologyError::DuplicateLairName(name));
        }

        let lair = Lair::new(name, cwd);
        let id = lair.id;
        self.insert_lair_at(expected, lair)?;
        Ok(&self.lairs[&id])
    }

    pub fn insert_lair_at(
        &mut self,
        expected: TopologyRevision,
        lair: Lair,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        validate_name(&lair.name)?;
        if self.lairs.contains_key(&lair.id) {
            return Err(TopologyError::DuplicateLairId(lair.id));
        }
        if self.lairs.values().any(|current| current.name == lair.name) {
            return Err(TopologyError::DuplicateLairName(lair.name));
        }
        self.validate_new_dojos(&lair.dojos)?;
        self.lairs.insert(lair.id, lair);
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn remove_lair(&mut self, id: LairId) -> Option<Lair> {
        let removed = self.lairs.remove(&id);
        if let Some(lair) = &removed {
            for dojo in &lair.dojos {
                self.floating.remove(&dojo.id);
            }
            self.advance_revision();
        }
        removed
    }

    /// Inserts a new leaf beside `target` and commits one topology revision.
    pub fn split_splint(
        &mut self,
        target: SplintId,
        new_splint: Splint,
        axis: Axis,
        side: SplitSide,
        ratio: SplitRatio,
    ) -> Result<TopologyRevision, TopologyError> {
        self.split_splint_at(self.revision, target, new_splint, axis, side, ratio)
    }

    pub fn split_splint_at(
        &mut self,
        expected: TopologyRevision,
        target: SplintId,
        new_splint: Splint,
        axis: Axis,
        side: SplitSide,
        ratio: SplitRatio,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(new_splint.id).is_some() {
            return Err(TopologyError::DuplicateSplintId(new_splint.id));
        }
        if self.find_floating_splint(target).is_some() {
            return Err(TopologyError::SplintIsFloating(target));
        }

        let dojo = self
            .lairs
            .values_mut()
            .flat_map(|lair| &mut lair.dojos)
            .find(|dojo| dojo.root.find_splint(target).is_some())
            .ok_or(TopologyError::SplintNotFound(target))?;
        if !dojo.root.split(target, new_splint, axis, side, ratio) {
            return Err(TopologyError::SplintNotFound(target));
        }

        self.advance_revision();
        Ok(self.revision)
    }

    /// Removes an exited leaf, collapsing its parent or removing its final Dojo,
    /// or removes an exited floating Splint.
    pub fn close_splint(&mut self, id: SplintId) -> Result<TopologyRevision, TopologyError> {
        self.close_splint_at(self.revision, id)
    }

    pub fn close_splint_at(
        &mut self,
        expected: TopologyRevision,
        id: SplintId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let splint = self
            .find_splint(id)
            .ok_or(TopologyError::SplintNotFound(id))?;
        if !matches!(splint.state, SplintState::Exited(_)) {
            return Err(TopologyError::SplintStillLive(id));
        }

        if self.find_floating_splint(id).is_some() {
            return self.close_floating_splint_at(expected, id);
        }

        let (lair_id, dojo_index) = self
            .locate_tiled_splint(id)
            .ok_or(TopologyError::SplintNotFound(id))?;
        let dojo_id = self.lairs[&lair_id].dojos[dojo_index].id;
        let is_last_tiled = self.lairs[&lair_id].dojos[dojo_index].root.splint_count() == 1;
        if is_last_tiled && self.dojo_has_live_floating(dojo_id) {
            return Err(TopologyError::DojoStillLive(dojo_id));
        }
        // Removing one tile must never discard unrelated exited panes or their history.
        if is_last_tiled && !self.floating_splints(dojo_id).is_empty() {
            return Err(TopologyError::DojoHasFloatingSplints(dojo_id));
        }

        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        let root = lair.dojos[dojo_index].root.clone();
        match root.remove(id) {
            Ok(Some(root)) => {
                let dojo = &mut lair.dojos[dojo_index];
                dojo.root = root;
                if dojo.default_focus == id {
                    dojo.default_focus = dojo.root.first_splint_id();
                }
            }
            Ok(None) => {
                lair.dojos.remove(dojo_index);
                self.floating.remove(&dojo_id);
            }
            Err(_) => return Err(TopologyError::SplintNotFound(id)),
        }

        self.advance_revision();
        Ok(self.revision)
    }

    pub fn set_split_ratio_at(
        &mut self,
        expected: TopologyRevision,
        target: SplintId,
        ancestor: u16,
        ratio: SplitRatio,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_floating_splint(target).is_some() {
            return Err(TopologyError::SplintIsFloating(target));
        }
        let dojo = self
            .lairs
            .values_mut()
            .flat_map(|lair| &mut lair.dojos)
            .find(|dojo| dojo.root.find_splint(target).is_some())
            .ok_or(TopologyError::SplintNotFound(target))?;
        if !dojo.root.set_ancestor_ratio(target, ancestor, ratio) {
            return Err(TopologyError::SplintHasNoParent(target));
        }
        self.advance_revision();
        Ok(self.revision)
    }

    /// Swaps two distinct tiled Splints within the same Dojo, preserving IDs,
    /// launch metadata, incarnation, and runtime state.
    pub fn swap_splints_at(
        &mut self,
        expected: TopologyRevision,
        first: SplintId,
        second: SplintId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(first).is_none() {
            return Err(TopologyError::SplintNotFound(first));
        }
        if self.find_splint(second).is_none() {
            return Err(TopologyError::SplintNotFound(second));
        }
        if first == second {
            return Err(TopologyError::SameSplint(first));
        }
        let (first_lair, first_dojo_index) = self
            .locate_tiled_splint(first)
            .ok_or(TopologyError::SplintIsFloating(first))?;
        let (second_lair, second_dojo_index) = self
            .locate_tiled_splint(second)
            .ok_or(TopologyError::SplintIsFloating(second))?;
        if first_lair != second_lair || first_dojo_index != second_dojo_index {
            return Err(TopologyError::SplintsInDifferentDojos { first, second });
        }
        let dojo = &mut self
            .lairs
            .get_mut(&first_lair)
            .ok_or(TopologyError::LairNotFound(first_lair))?
            .dojos[first_dojo_index];
        if !dojo.root.swap_splints(first, second) {
            return Err(TopologyError::SplintNotFound(first));
        }
        self.advance_revision();
        Ok(self.revision)
    }

    /// Rotates tiled leaf Splints within a Dojo's layout tree in pre-order.
    pub fn rotate_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        direction: RotateDirection,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let dojo = self
            .find_dojo_mut(dojo_id)
            .ok_or(TopologyError::DojoNotFound(dojo_id))?;
        dojo.root.rotate(direction);
        self.advance_revision();
        Ok(self.revision)
    }

    /// Flips the orientation (`Horizontal` <-> `Vertical`) of the immediate
    /// parent split containing `target`.
    pub fn transpose_split_at(
        &mut self,
        expected: TopologyRevision,
        target: SplintId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_floating_splint(target).is_some() {
            return Err(TopologyError::SplintIsFloating(target));
        }
        let dojo = self
            .lairs
            .values_mut()
            .flat_map(|lair| &mut lair.dojos)
            .find(|dojo| dojo.root.find_splint(target).is_some())
            .ok_or(TopologyError::SplintNotFound(target))?;
        if !dojo.root.transpose_parent(target) {
            return Err(TopologyError::SplintHasNoParent(target));
        }
        self.advance_revision();
        Ok(self.revision)
    }

    /// Rebalances split ratios proportionally by leaf count across a Dojo's
    /// tiled layout tree.
    pub fn equalize_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let dojo = self
            .find_dojo_mut(dojo_id)
            .ok_or(TopologyError::DojoNotFound(dojo_id))?;
        let _ = dojo.root.equalize();
        self.advance_revision();
        Ok(self.revision)
    }

    /// Moves a tiled Splint out of its current Dojo into a newly created Dojo in
    /// the same Lair, preserving its exact [`SplintId`], incarnation, launch
    /// metadata, and state.
    ///
    /// Fails if the source Dojo has only one tiled Splint, if the Splint is
    /// floating, if the requested name is invalid or default numbering is
    /// exhausted, or if adding the new Dojo would exceed durable document size
    /// capacity for a persistent Lair.
    pub fn break_splint_to_dojo_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
        dojo_name: Option<String>,
    ) -> Result<(DojoId, TopologyRevision), TopologyError> {
        self.check_revision(expected)?;
        let explicit_name = dojo_name.map(|name| normalized_name(&name)).transpose()?;
        if self.find_splint(splint_id).is_none() {
            return Err(TopologyError::SplintNotFound(splint_id));
        }
        let (lair_id, dojo_index) = self
            .locate_tiled_splint(splint_id)
            .ok_or(TopologyError::SplintIsFloating(splint_id))?;
        let lair = &self.lairs[&lair_id];
        if lair.dojos[dojo_index].root.splint_count() <= 1 {
            return Err(TopologyError::CannotBreakOnlySplint(splint_id));
        }
        let name = match explicit_name {
            Some(name) => name,
            None => lair.next_default_dojo_name()?,
        };
        let is_persistent = lair.lifetime.is_persistent();

        let mut candidate = self.clone();
        let candidate_lair = candidate
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        let source_root = candidate_lair.dojos[dojo_index].root.clone();
        let Ok((extracted, Some(remaining_root))) = source_root.extract(splint_id) else {
            return Err(TopologyError::CannotBreakOnlySplint(splint_id));
        };
        let source_dojo = &mut candidate_lair.dojos[dojo_index];
        source_dojo.root = remaining_root;
        if source_dojo.default_focus == splint_id {
            source_dojo.default_focus = source_dojo.root.first_splint_id();
        }
        let new_dojo_id = DojoId::new();
        candidate_lair.dojos.push(Dojo {
            id: new_dojo_id,
            name,
            default_focus: extracted.id,
            root: LayoutNode::Leaf(extracted),
        });
        candidate.advance_revision();

        if is_persistent
            && matches!(
                TopologyDocument::from_topology(&candidate).and_then(|doc| doc.encode()),
                Err(PersistenceError::DocumentTooLarge)
            )
        {
            return Err(TopologyError::DocumentTooLarge);
        }

        let committed = candidate.revision;
        *self = candidate;
        Ok((new_dojo_id, committed))
    }

    /// Moves a tiled Splint (`source`) into the Dojo containing `target` (within
    /// the same Lair) by splitting `target` along `axis` and `side` with `ratio`.
    ///
    /// Rejects moving a Splint onto itself, moving floating Splints, moving
    /// across Lairs, or exceeding target Dojo Splint/depth limits.
    ///
    /// When `source` is the only tiled Splint in its source Dojo:
    /// - If the source Dojo still owns floating Splints, the move fails with
    ///   [`TopologyError::DojoHasFloatingSplints`] so no floating Splints are
    ///   silently orphaned or dropped.
    /// - Otherwise, the empty source Dojo is removed from the Lair, matching
    ///   [`Self::close_splint_at`].
    pub fn join_splint_into_dojo_at(
        &mut self,
        expected: TopologyRevision,
        source: SplintId,
        target: SplintId,
        axis: Axis,
        side: SplitSide,
        ratio: SplitRatio,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(source).is_none() {
            return Err(TopologyError::SplintNotFound(source));
        }
        if self.find_splint(target).is_none() {
            return Err(TopologyError::SplintNotFound(target));
        }
        if source == target {
            return Err(TopologyError::SameSplint(source));
        }
        let (source_lair_id, source_dojo_index) = self
            .locate_tiled_splint(source)
            .ok_or(TopologyError::SplintIsFloating(source))?;
        let (target_lair_id, mut target_dojo_index) = self
            .locate_tiled_splint(target)
            .ok_or(TopologyError::SplintIsFloating(target))?;
        if source_lair_id != target_lair_id {
            return Err(TopologyError::SplintsInDifferentLairs {
                source_splint: source,
                target_splint: target,
            });
        }

        if source_dojo_index == target_dojo_index {
            return self.reparent_splint_in_dojo(
                source_lair_id,
                source_dojo_index,
                source,
                target,
                axis,
                side,
                ratio,
            );
        }

        let source_dojo_id = self.lairs[&source_lair_id].dojos[source_dojo_index].id;
        let target_dojo_id = self.lairs[&target_lair_id].dojos[target_dojo_index].id;
        let source_single = self.lairs[&source_lair_id].dojos[source_dojo_index]
            .root
            .splint_count()
            == 1;
        if source_single && !self.floating_splints(source_dojo_id).is_empty() {
            return Err(TopologyError::DojoHasFloatingSplints(source_dojo_id));
        }

        let target_total = self.lairs[&target_lair_id].dojos[target_dojo_index]
            .root
            .splint_count()
            + self.floating_splints(target_dojo_id).len();
        if target_total >= MAX_SPLINTS_PER_DOJO {
            return Err(TopologyError::DojoSplintLimitReached {
                dojo_id: target_dojo_id,
                limit: MAX_SPLINTS_PER_DOJO,
            });
        }
        let target_depth = self.lairs[&target_lair_id].dojos[target_dojo_index]
            .root
            .depth_of(target)
            .ok_or(TopologyError::SplintNotFound(target))?;
        if target_depth + 1 > MAX_LAYOUT_DEPTH {
            return Err(TopologyError::LayoutTooDeep {
                dojo_id: target_dojo_id,
                max_depth: MAX_LAYOUT_DEPTH,
            });
        }

        let lair = self
            .lairs
            .get_mut(&source_lair_id)
            .ok_or(TopologyError::LairNotFound(source_lair_id))?;
        let source_root = lair.dojos[source_dojo_index].root.clone();
        let Ok((extracted, remaining)) = source_root.extract(source) else {
            return Err(TopologyError::SplintNotFound(source));
        };
        if let Some(new_root) = remaining {
            let source_dojo = &mut lair.dojos[source_dojo_index];
            source_dojo.root = new_root;
            if source_dojo.default_focus == source {
                source_dojo.default_focus = source_dojo.root.first_splint_id();
            }
        } else {
            lair.dojos.remove(source_dojo_index);
            self.floating.remove(&source_dojo_id);
            if source_dojo_index < target_dojo_index {
                target_dojo_index -= 1;
            }
        }
        let split_ok = lair.dojos[target_dojo_index]
            .root
            .split(target, extracted, axis, side, ratio);
        debug_assert!(
            split_ok,
            "validated target Splint must exist in target Dojo"
        );

        self.advance_revision();
        Ok(self.revision)
    }

    #[allow(clippy::too_many_arguments)]
    fn reparent_splint_in_dojo(
        &mut self,
        lair_id: LairId,
        dojo_index: usize,
        source: SplintId,
        target: SplintId,
        axis: Axis,
        side: SplitSide,
        ratio: SplitRatio,
    ) -> Result<TopologyRevision, TopologyError> {
        let dojo_id = self.lairs[&lair_id].dojos[dojo_index].id;
        let current_root = self.lairs[&lair_id].dojos[dojo_index].root.clone();
        let Ok((extracted, Some(mut collapsed))) = current_root.extract(source) else {
            return Err(TopologyError::SplintNotFound(source));
        };
        let target_depth = collapsed
            .depth_of(target)
            .ok_or(TopologyError::SplintNotFound(target))?;
        if target_depth + 1 > MAX_LAYOUT_DEPTH {
            return Err(TopologyError::LayoutTooDeep {
                dojo_id,
                max_depth: MAX_LAYOUT_DEPTH,
            });
        }
        if !collapsed.split(target, extracted, axis, side, ratio) {
            return Err(TopologyError::SplintNotFound(target));
        }
        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        lair.dojos[dojo_index].root = collapsed;
        self.advance_revision();
        Ok(self.revision)
    }

    /// Attaches a bounded floating / scratchpad Splint to a Dojo.
    pub fn add_floating_splint_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        splint: Splint,
        visible: bool,
        rect: FloatingRect,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(splint.id).is_some() {
            return Err(TopologyError::DuplicateSplintId(splint.id));
        }
        let tiled_count = self
            .find_dojo(dojo_id)
            .ok_or(TopologyError::DojoNotFound(dojo_id))?
            .root
            .splint_count();
        let floating_count = self.floating_splints(dojo_id).len();
        if floating_count >= MAX_FLOATING_SPLINTS_PER_DOJO {
            return Err(TopologyError::TooManyFloatingSplints {
                dojo_id,
                limit: MAX_FLOATING_SPLINTS_PER_DOJO,
            });
        }
        if tiled_count + floating_count >= MAX_SPLINTS_PER_DOJO {
            return Err(TopologyError::DojoSplintLimitReached {
                dojo_id,
                limit: MAX_SPLINTS_PER_DOJO,
            });
        }
        self.floating
            .entry(dojo_id)
            .or_default()
            .push(FloatingSplint::new(splint, visible, rect));
        self.advance_revision();
        Ok(self.revision)
    }

    /// Toggles a floating Splint's visibility and returns `(new_revision, visible)`.
    pub fn toggle_floating_splint_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
    ) -> Result<(TopologyRevision, bool), TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(splint_id).is_none() {
            return Err(TopologyError::SplintNotFound(splint_id));
        }
        let entry = self
            .find_floating_splint_mut(splint_id)
            .ok_or(TopologyError::SplintNotFloating(splint_id))?;
        entry.visible = !entry.visible;
        let visible = entry.visible;
        self.advance_revision();
        Ok((self.revision, visible))
    }

    /// Updates a floating Splint's normalized bounding rectangle.
    pub fn set_floating_rect_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
        rect: FloatingRect,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(splint_id).is_none() {
            return Err(TopologyError::SplintNotFound(splint_id));
        }
        let entry = self
            .find_floating_splint_mut(splint_id)
            .ok_or(TopologyError::SplintNotFloating(splint_id))?;
        entry.rect = rect;
        self.advance_revision();
        Ok(self.revision)
    }

    /// Removes an exited floating Splint from its owning Dojo.
    pub fn close_floating_splint_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if self.find_splint(splint_id).is_none() {
            return Err(TopologyError::SplintNotFound(splint_id));
        }
        let (dojo_id, index) = self
            .locate_floating_splint(splint_id)
            .ok_or(TopologyError::SplintNotFloating(splint_id))?;
        if !matches!(
            self.floating[&dojo_id][index].splint.state,
            SplintState::Exited(_)
        ) {
            return Err(TopologyError::SplintStillLive(splint_id));
        }
        if let Some(entries) = self.floating.get_mut(&dojo_id) {
            entries.remove(index);
            if entries.is_empty() {
                self.floating.remove(&dojo_id);
            }
        }
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn new_dojo_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
        dojo: Dojo,
    ) -> Result<TopologyRevision, TopologyError> {
        self.new_dojo_with_promotion_at(expected, lair_id, dojo, false)
            .map(|(revision, _)| revision)
    }

    /// Atomically promotes a transient Lair when requested and appends one Dojo.
    pub fn new_dojo_with_promotion_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
        dojo: Dojo,
        promote_transient_lair: bool,
    ) -> Result<(TopologyRevision, bool), TopologyError> {
        self.check_revision(expected)?;
        self.validate_new_dojos(std::slice::from_ref(&dojo))?;
        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        let promoted = promote_transient_lair && lair.lifetime == LairLifetime::Transient;
        if promoted {
            lair.lifetime = LairLifetime::Persistent;
        }
        lair.dojos.push(dojo);
        self.advance_revision();
        Ok((self.revision, promoted))
    }

    /// Atomically appends a complete bounded Dojo set and optionally renames its Lair.
    pub fn materialize_dojos_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
        rename: Option<String>,
        dojos: Vec<Dojo>,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        if dojos.is_empty() {
            return Err(TopologyError::EmptyDojoSet);
        }
        self.validate_new_dojos(&dojos)?;
        let rename = rename.map(|name| normalized_name(&name)).transpose()?;
        if let Some(name) = rename.as_ref()
            && self
                .lairs
                .values()
                .any(|lair| lair.id != lair_id && lair.name == *name)
        {
            return Err(TopologyError::DuplicateLairName(name.clone()));
        }
        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        if let Some(rename) = rename {
            lair.name = rename;
        }
        lair.dojos.extend(dojos);
        self.advance_revision();
        Ok(self.revision)
    }

    /// Atomically inserts a new Lair containing only the supplied complete Dojos.
    pub fn materialize_lair_at(
        &mut self,
        expected: TopologyRevision,
        name: impl Into<String>,
        dojos: Vec<Dojo>,
    ) -> Result<(LairId, TopologyRevision), TopologyError> {
        self.materialize_lair_with_provenance_at(expected, name, dojos, None)
    }

    pub fn materialize_lair_with_provenance_at(
        &mut self,
        expected: TopologyRevision,
        name: impl Into<String>,
        dojos: Vec<Dojo>,
        provenance: Option<String>,
    ) -> Result<(LairId, TopologyRevision), TopologyError> {
        self.check_revision(expected)?;
        if dojos.is_empty() {
            return Err(TopologyError::EmptyDojoSet);
        }
        let name = normalized_name(&name.into())?;
        if self.lairs.values().any(|lair| lair.name == name) {
            return Err(TopologyError::DuplicateLairName(name));
        }
        self.validate_new_dojos(&dojos)?;
        let lair_id = LairId::new();
        self.lairs.insert(
            lair_id,
            Lair {
                id: lair_id,
                name,
                lifetime: LairLifetime::Persistent,
                retention: LairRetention::Disposable,
                provenance,
                dojos,
            },
        );
        self.advance_revision();
        Ok((lair_id, self.revision))
    }

    pub fn close_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.remove_dojo_at(expected, dojo_id, false)
    }

    /// Removes a Dojo whose live processes the caller is terminating, as
    /// [`Self::terminate_lair_at`] does for a whole Lair.
    pub fn terminate_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.remove_dojo_at(expected, dojo_id, true)
    }

    fn remove_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        allow_live: bool,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let (lair_id, index) = self
            .lairs
            .iter()
            .find_map(|(&lair_id, lair)| {
                lair.dojos
                    .iter()
                    .position(|dojo| dojo.id == dojo_id)
                    .map(|index| (lair_id, index))
            })
            .ok_or(TopologyError::DojoNotFound(dojo_id))?;
        if !allow_live
            && (!self.lairs[&lair_id].dojos[index].root.all_exited()
                || self.dojo_has_live_floating(dojo_id))
        {
            return Err(TopologyError::DojoStillLive(dojo_id));
        }
        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        lair.dojos.remove(index);
        self.floating.remove(&dojo_id);
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn terminate_lair_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let removed = self
            .lairs
            .remove(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        for dojo in &removed.dojos {
            self.floating.remove(&dojo.id);
        }
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn set_lair_retention_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
        retention: LairRetention,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let lair = self
            .lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?;
        if !lair.lifetime.is_persistent() {
            return Err(TopologyError::TransientLairRetention(lair_id));
        }
        lair.retention = retention;
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn rename_lair_at(
        &mut self,
        expected: TopologyRevision,
        lair_id: LairId,
        name: impl Into<String>,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let name = normalized_name(&name.into())?;
        if self
            .lairs
            .values()
            .any(|lair| lair.id != lair_id && lair.name == name)
        {
            return Err(TopologyError::DuplicateLairName(name));
        }
        self.lairs
            .get_mut(&lair_id)
            .ok_or(TopologyError::LairNotFound(lair_id))?
            .name = name;
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn rename_dojo_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        name: impl Into<String>,
    ) -> Result<TopologyRevision, TopologyError> {
        self.rename_dojo_with_promotion_at(expected, dojo_id, name, false)
            .map(|(revision, _)| revision)
    }

    /// Atomically promotes a transient Lair when requested and renames one Dojo.
    pub fn rename_dojo_with_promotion_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        name: impl Into<String>,
        promote_transient_lair: bool,
    ) -> Result<(TopologyRevision, bool), TopologyError> {
        self.check_revision(expected)?;
        let name = normalized_name(&name.into())?;
        let lair = self
            .lairs
            .values_mut()
            .find(|lair| lair.dojos.iter().any(|dojo| dojo.id == dojo_id))
            .ok_or(TopologyError::DojoNotFound(dojo_id))?;
        let promoted = promote_transient_lair && lair.lifetime == LairLifetime::Transient;
        if promoted {
            lair.lifetime = LairLifetime::Persistent;
        }
        lair.dojos
            .iter_mut()
            .find(|dojo| dojo.id == dojo_id)
            .ok_or(TopologyError::DojoNotFound(dojo_id))?
            .name = name;
        self.advance_revision();
        Ok((self.revision, promoted))
    }

    pub fn set_dojo_default_focus_at(
        &mut self,
        expected: TopologyRevision,
        dojo_id: DojoId,
        splint_id: SplintId,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let dojo = self
            .find_dojo_mut(dojo_id)
            .ok_or(TopologyError::DojoNotFound(dojo_id))?;
        if dojo.root.find_splint(splint_id).is_none() {
            return Err(TopologyError::InvalidDojoDefaultFocus { dojo_id, splint_id });
        }
        dojo.default_focus = splint_id;
        self.advance_revision();
        Ok(self.revision)
    }

    pub fn rename_splint_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
        title: impl Into<String>,
    ) -> Result<TopologyRevision, TopologyError> {
        self.check_revision(expected)?;
        let title = normalized_name(&title.into())?;
        let splint = self
            .find_splint_mut(splint_id)
            .ok_or(TopologyError::SplintNotFound(splint_id))?;
        splint.title = title;
        // Any rename pins the title, even to the default text.
        splint.title_set = true;
        self.advance_revision();
        Ok(self.revision)
    }

    /// Restores a Splint's default title and clears its rename, so windows
    /// may show its foreground app's name again. Returns `None`, changing
    /// nothing and keeping the revision, when the Splint already uses the
    /// default title.
    pub fn reset_splint_title_at(
        &mut self,
        expected: TopologyRevision,
        splint_id: SplintId,
    ) -> Result<Option<TopologyRevision>, TopologyError> {
        self.check_revision(expected)?;
        let splint = self
            .find_splint_mut(splint_id)
            .ok_or(TopologyError::SplintNotFound(splint_id))?;
        if splint.uses_default_title() {
            return Ok(None);
        }
        crate::DEFAULT_SPLINT_TITLE.clone_into(&mut splint.title);
        splint.title_set = false;
        self.advance_revision();
        Ok(Some(self.revision))
    }

    /// Replaces launch metadata and marks an exited Splint running without changing topology.
    pub fn commit_relaunch(
        &mut self,
        id: SplintId,
        cwd: PathBuf,
        command: Vec<String>,
    ) -> Result<(), TopologyError> {
        let splint = self
            .find_splint_mut(id)
            .ok_or(TopologyError::SplintNotFound(id))?;
        if !matches!(splint.state, SplintState::Exited(_)) {
            return Err(TopologyError::SplintStillLive(id));
        }
        splint.cwd = cwd;
        splint.command = command;
        splint.state = SplintState::Running;
        Ok(())
    }

    pub fn set_splint_launch_metadata(
        &mut self,
        id: SplintId,
        launch: crate::SplintLaunchMetadata,
    ) -> bool {
        self.find_splint_mut(id).is_some_and(|splint| {
            *splint.launch = launch;
            true
        })
    }

    pub fn set_splint_last_incarnation(&mut self, id: SplintId, incarnation: u64) -> bool {
        self.find_splint_mut(id).is_some_and(|splint| {
            splint.last_incarnation = Some(incarnation);
            true
        })
    }

    pub fn set_splint_dimensions(&mut self, id: SplintId, columns: u16, rows: u16) -> bool {
        self.find_splint_mut(id).is_some_and(|splint| {
            let changed = splint.launch.columns != columns || splint.launch.rows != rows;
            splint.launch.columns = columns;
            splint.launch.rows = rows;
            changed
        })
    }

    pub fn set_splint_state(&mut self, id: SplintId, state: SplintState) -> bool {
        self.find_splint_mut(id).is_some_and(|splint| {
            splint.state = state;
            true
        })
    }

    #[must_use]
    pub fn revision(&self) -> TopologyRevision {
        self.revision
    }

    #[must_use]
    pub fn find_lair(&self, id: LairId) -> Option<&Lair> {
        self.lairs.get(&id)
    }

    #[must_use]
    pub fn find_dojo(&self, id: DojoId) -> Option<&Dojo> {
        self.lairs
            .values()
            .flat_map(|lair| &lair.dojos)
            .find(|dojo| dojo.id == id)
    }

    #[must_use]
    pub fn find_splint(&self, id: SplintId) -> Option<&Splint> {
        self.lairs
            .values()
            .flat_map(|lair| &lair.dojos)
            .find_map(|dojo| dojo.root.find_splint(id))
            .or_else(|| {
                self.floating
                    .values()
                    .flat_map(|entries| entries.iter())
                    .find(|entry| entry.splint.id == id)
                    .map(|entry| &entry.splint)
            })
    }

    #[must_use]
    pub fn floating_splints(&self, dojo_id: DojoId) -> &[FloatingSplint] {
        self.floating.get(&dojo_id).map_or(&[], Vec::as_slice)
    }

    /// Removes floating metadata from a transport copy for a tiled-only peer.
    /// The revision still identifies the complete daemon topology.
    pub fn project_tiled_only(&mut self) {
        self.floating.clear();
    }

    #[must_use]
    pub fn find_floating_splint(&self, id: SplintId) -> Option<(DojoId, &FloatingSplint)> {
        self.floating.iter().find_map(|(&dojo_id, entries)| {
            entries
                .iter()
                .find(|entry| entry.splint.id == id)
                .map(|entry| (dojo_id, entry))
        })
    }

    fn find_dojo_mut(&mut self, id: DojoId) -> Option<&mut Dojo> {
        self.lairs
            .values_mut()
            .flat_map(|lair| &mut lair.dojos)
            .find(|dojo| dojo.id == id)
    }

    fn find_splint_mut(&mut self, id: SplintId) -> Option<&mut Splint> {
        self.lairs
            .values_mut()
            .flat_map(|lair| &mut lair.dojos)
            .find_map(|dojo| dojo.root.find_splint_mut(id))
            .or_else(|| {
                self.floating
                    .values_mut()
                    .flat_map(|entries| entries.iter_mut())
                    .find(|entry| entry.splint.id == id)
                    .map(|entry| &mut entry.splint)
            })
    }

    fn locate_tiled_splint(&self, id: SplintId) -> Option<(LairId, usize)> {
        self.lairs.iter().find_map(|(&lair_id, lair)| {
            lair.dojos
                .iter()
                .position(|dojo| dojo.root.find_splint(id).is_some())
                .map(|dojo_index| (lair_id, dojo_index))
        })
    }

    fn locate_floating_splint(&self, id: SplintId) -> Option<(DojoId, usize)> {
        self.floating.iter().find_map(|(&dojo_id, entries)| {
            entries
                .iter()
                .position(|entry| entry.splint.id == id)
                .map(|index| (dojo_id, index))
        })
    }

    fn find_floating_splint_mut(&mut self, id: SplintId) -> Option<&mut FloatingSplint> {
        self.floating
            .values_mut()
            .flat_map(|entries| entries.iter_mut())
            .find(|entry| entry.splint.id == id)
    }

    fn dojo_has_live_floating(&self, dojo_id: DojoId) -> bool {
        self.floating_splints(dojo_id)
            .iter()
            .any(|entry| !matches!(entry.splint.state, SplintState::Exited(_)))
    }

    #[must_use]
    pub fn lairs(&self) -> impl ExactSizeIterator<Item = &Lair> {
        self.lairs.values()
    }

    /// A read-only view holding only the Lairs `keep` selects, at the same
    /// revision, for a reader allowed to see some Lairs. It commits nothing.
    #[must_use]
    pub fn retaining_lairs(mut self, mut keep: impl FnMut(LairId) -> bool) -> Self {
        self.lairs.retain(|id, _| keep(*id));
        let kept_dojos: HashSet<DojoId> = self
            .lairs
            .values()
            .flat_map(|lair| lair.dojos.iter().map(|dojo| dojo.id))
            .collect();
        self.floating
            .retain(|dojo_id, entries| kept_dojos.contains(dojo_id) && !entries.is_empty());
        self
    }

    fn validate_new_dojos(&self, dojos: &[Dojo]) -> Result<(), TopologyError> {
        let mut dojo_ids = HashSet::new();
        let mut splint_ids = HashSet::new();
        for dojo in dojos {
            validate_name(&dojo.name)?;
            if self.find_dojo(dojo.id).is_some() || !dojo_ids.insert(dojo.id) {
                return Err(TopologyError::DuplicateDojoId(dojo.id));
            }
            if dojo.root.find_splint(dojo.default_focus).is_none() {
                return Err(TopologyError::InvalidDojoDefaultFocus {
                    dojo_id: dojo.id,
                    splint_id: dojo.default_focus,
                });
            }
            collect_new_splint_ids(self, &dojo.root, &mut splint_ids)?;
        }
        Ok(())
    }

    fn check_revision(&self, expected: TopologyRevision) -> Result<(), TopologyError> {
        if expected != self.revision {
            return Err(TopologyError::StaleTopology {
                expected,
                current: self.revision,
            });
        }
        Ok(())
    }

    fn advance_revision(&mut self) {
        self.revision.0 = self
            .revision
            .0
            .checked_add(1)
            .expect("topology revision exhausted");
    }
}

fn normalized_name(value: &str) -> Result<String, TopologyError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(TopologyError::EmptyName);
    }
    if trimmed.len() > MAX_NAME_BYTES {
        return Err(TopologyError::NameTooLong);
    }
    Ok(trimmed.to_owned())
}

fn validate_name(value: &str) -> Result<(), TopologyError> {
    normalized_name(value).map(|_| ())
}

fn collect_new_splint_ids(
    topology: &Topology,
    node: &LayoutNode,
    ids: &mut HashSet<SplintId>,
) -> Result<(), TopologyError> {
    match node {
        LayoutNode::Leaf(splint) => {
            if topology.find_splint(splint.id).is_some() || !ids.insert(splint.id) {
                return Err(TopologyError::DuplicateSplintId(splint.id));
            }
        }
        LayoutNode::Branch { first, second, .. } => {
            collect_new_splint_ids(topology, first, ids)?;
            collect_new_splint_ids(topology, second, ids)?;
        }
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TopologyError {
    #[error("name cannot be empty")]
    EmptyName,
    #[error("name cannot exceed 128 UTF-8 bytes")]
    NameTooLong,
    #[error("a Lair named '{0}' already exists")]
    DuplicateLairName(String),
    #[error("Lair {0:?} does not exist")]
    LairNotFound(LairId),
    #[error("Lair {0:?} already exists")]
    DuplicateLairId(LairId),
    #[error("transient Lair {0:?} cannot be saved or pinned")]
    TransientLairRetention(LairId),
    #[error("Dojo {0:?} does not exist")]
    DojoNotFound(DojoId),
    #[error("default Dojo numbering is exhausted")]
    DefaultDojoNameExhausted,
    #[error("preset materialization requires at least one Dojo")]
    EmptyDojoSet,
    #[error("Dojo {0:?} already exists")]
    DuplicateDojoId(DojoId),
    #[error("Dojo {0:?} still contains a live Splint")]
    DojoStillLive(DojoId),
    #[error("Dojo {dojo_id:?} default focus references missing Splint {splint_id:?}")]
    InvalidDojoDefaultFocus {
        dojo_id: DojoId,
        splint_id: SplintId,
    },
    #[error("Splint {0:?} does not exist")]
    SplintNotFound(SplintId),
    #[error("Splint {0:?} already exists")]
    DuplicateSplintId(SplintId),
    #[error("Splint {0:?} is still live")]
    SplintStillLive(SplintId),
    #[error("Splint {0:?} has no parent split")]
    SplintHasNoParent(SplintId),
    #[error("cannot target the same Splint {0:?} twice")]
    SameSplint(SplintId),
    #[error("Splints {first:?} and {second:?} are in different Dojos")]
    SplintsInDifferentDojos { first: SplintId, second: SplintId },
    #[error("Splints {source_splint:?} and {target_splint:?} are in different Lairs")]
    SplintsInDifferentLairs {
        source_splint: SplintId,
        target_splint: SplintId,
    },
    #[error("Splint {0:?} is the only tiled Splint in its Dojo")]
    CannotBreakOnlySplint(SplintId),
    #[error("Splint {0:?} is a floating Splint")]
    SplintIsFloating(SplintId),
    #[error("Splint {0:?} is not a floating Splint")]
    SplintNotFloating(SplintId),
    #[error("Dojo {0:?} still contains floating Splints")]
    DojoHasFloatingSplints(DojoId),
    #[error("Dojo {dojo_id:?} cannot exceed {limit} floating Splints")]
    TooManyFloatingSplints { dojo_id: DojoId, limit: usize },
    #[error("Dojo {dojo_id:?} cannot exceed {limit} Splints")]
    DojoSplintLimitReached { dojo_id: DojoId, limit: usize },
    #[error("Dojo {dojo_id:?} layout depth cannot exceed {max_depth}")]
    LayoutTooDeep { dojo_id: DojoId, max_depth: usize },
    #[error("topology metadata exceeds its durable size limit")]
    DocumentTooLarge,
    #[error("topology revision is stale: expected {expected:?}, current {current:?}")]
    StaleTopology {
        expected: TopologyRevision,
        current: TopologyRevision,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_dojo_names_start_at_one_and_advance_past_the_highest_exact_number() {
        let mut lair = Lair::new("main", PathBuf::from("/tmp"));
        assert_eq!(lair.dojos[0].name, "Dojo 1");
        assert_eq!(lair.next_default_dojo_name().unwrap(), "Dojo 2");

        lair.dojos
            .push(Dojo::with_shell("Dojo 3", PathBuf::from("/tmp")));
        lair.dojos
            .push(Dojo::with_shell("logs", PathBuf::from("/tmp")));
        assert_eq!(lair.next_default_dojo_name().unwrap(), "Dojo 4");
    }

    #[test]
    fn legacy_and_empty_lairs_begin_numbering_at_one() {
        let mut lair = Lair::new("main", PathBuf::from("/tmp"));
        lair.dojos[0].name = "terminal".to_owned();
        assert_eq!(lair.next_default_dojo_name().unwrap(), "Dojo 1");

        lair.dojos.clear();
        assert_eq!(lair.next_default_dojo_name().unwrap(), "Dojo 1");
    }

    #[test]
    fn default_dojo_names_ignore_noncanonical_numbers_and_reject_exhaustion() {
        let mut lair = Lair::new("main", PathBuf::from("/tmp"));
        for name in [
            "dojo 9",
            "Dojo 0",
            "Dojo 02",
            "Dojo +8",
            "Dojo 7 ",
            "Dojo 18446744073709551616",
        ] {
            lair.dojos
                .push(Dojo::with_shell(name, PathBuf::from("/tmp")));
        }
        assert_eq!(lair.next_default_dojo_name().unwrap(), "Dojo 2");

        lair.dojos.push(Dojo::with_shell(
            format!("Dojo {}", u64::MAX),
            PathBuf::from("/tmp"),
        ));
        assert_eq!(
            lair.next_default_dojo_name(),
            Err(TopologyError::DefaultDojoNameExhausted)
        );
    }

    #[test]
    fn transient_lairs_also_start_with_dojo_one() {
        let lair = Lair::transient("private", PathBuf::from("/tmp"));
        assert_eq!(lair.dojos[0].name, "Dojo 1");
    }

    #[test]
    fn tab_organization_promotes_transient_lairs_in_one_revision() {
        let mut topology = Topology::new();
        let transient = Lair::transient("private", PathBuf::from("/tmp"));
        let lair_id = transient.id;
        let initial_dojo_id = transient.dojos[0].id;
        topology
            .insert_lair_at(TopologyRevision::default(), transient)
            .unwrap();

        let expected = topology.revision();
        let (revision, promoted) = topology
            .new_dojo_with_promotion_at(
                expected,
                lair_id,
                Dojo::with_shell("Dojo 2", PathBuf::from("/tmp")),
                true,
            )
            .unwrap();
        assert!(promoted);
        assert_eq!(revision.get(), expected.get() + 1);
        assert_eq!(
            topology.find_lair(lair_id).unwrap().lifetime,
            LairLifetime::Persistent
        );
        assert_eq!(topology.find_lair(lair_id).unwrap().dojos.len(), 2);

        let expected = topology.revision();
        let (revision, promoted) = topology
            .rename_dojo_with_promotion_at(expected, initial_dojo_id, "work", true)
            .unwrap();
        assert!(!promoted);
        assert_eq!(revision.get(), expected.get() + 1);
        assert_eq!(topology.find_dojo(initial_dojo_id).unwrap().name, "work");
    }

    #[test]
    fn failed_tab_organization_does_not_partially_promote() {
        let mut topology = Topology::new();
        let transient = Lair::transient("private", PathBuf::from("/tmp"));
        let lair_id = transient.id;
        let dojo_id = transient.dojos[0].id;
        topology
            .insert_lair_at(TopologyRevision::default(), transient)
            .unwrap();
        let stale = TopologyRevision::default();

        assert!(
            topology
                .rename_dojo_with_promotion_at(stale, dojo_id, "work", true)
                .is_err()
        );
        assert_eq!(
            topology.find_lair(lair_id).unwrap().lifetime,
            LairLifetime::Transient
        );
        assert_eq!(topology.find_dojo(dojo_id).unwrap().name, "Dojo 1");
    }

    #[test]
    fn runtime_state_can_transition_and_failed_creation_can_roll_back() {
        let mut topology = Topology::new();
        let lair = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .clone();
        let splint_id = lair.dojos[0].root.find_splint_id_for_test();
        assert!(topology.set_splint_state(splint_id, SplintState::Running));
        assert_eq!(topology.remove_lair(lair.id).unwrap().id, lair.id);
        assert_eq!(topology.lairs().count(), 0);
    }

    #[test]
    fn lair_retention_is_revision_bound_and_rejects_transient_lairs() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let stale = topology.revision();
        topology
            .set_lair_retention_at(stale, lair_id, LairRetention::Saved)
            .unwrap();
        assert_eq!(
            topology.find_lair(lair_id).unwrap().retention,
            LairRetention::Saved
        );
        assert!(matches!(
            topology.set_lair_retention_at(stale, lair_id, LairRetention::Pinned),
            Err(TopologyError::StaleTopology { .. })
        ));

        let transient = Lair::transient("private", PathBuf::from("/tmp"));
        let transient_id = transient.id;
        topology
            .insert_lair_at(topology.revision(), transient)
            .unwrap();
        assert_eq!(
            topology.set_lair_retention_at(topology.revision(), transient_id, LairRetention::Saved),
            Err(TopologyError::TransientLairRetention(transient_id))
        );
    }

    #[test]
    fn atomic_lair_termination_checks_revision_and_removes_exact_lair() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let revision = topology.revision();
        assert_eq!(
            topology.terminate_lair_at(revision, lair_id).unwrap(),
            TopologyRevision(revision.0 + 1)
        );
        assert!(topology.lairs().all(|lair| lair.id != lair_id));
        assert!(matches!(
            topology.terminate_lair_at(revision, lair_id),
            Err(TopologyError::StaleTopology { .. })
        ));
    }

    #[test]
    fn a_lair_view_keeps_the_revision_and_only_the_selected_lairs() {
        let mut topology = Topology::new();
        let kept = topology
            .create_lair("kept", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        topology
            .create_lair("hidden", PathBuf::from("/tmp"))
            .unwrap();
        let revision = topology.revision();
        let view = topology.retaining_lairs(|id| id == kept);
        assert_eq!(view.revision(), revision);
        let ids: Vec<_> = view.lairs().map(|lair| lair.id).collect();
        assert_eq!(ids, [kept]);
    }

    #[test]
    fn rejects_duplicate_lair_names_but_allows_duplicate_dojo_names() {
        let mut topology = Topology::new();
        let first = topology
            .create_lair(" main ", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        assert_eq!(
            topology.create_lair("main", PathBuf::from("/tmp")),
            Err(TopologyError::DuplicateLairName("main".into()))
        );
        assert_eq!(
            topology.create_lair("x".repeat(129), PathBuf::from("/tmp")),
            Err(TopologyError::NameTooLong)
        );

        let duplicate_name = Dojo::with_shell("terminal", PathBuf::from("/var/tmp"));
        topology
            .new_dojo_at(topology.revision(), first, duplicate_name)
            .unwrap();
        assert_eq!(topology.find_lair(first).unwrap().dojos.len(), 2);
    }

    #[test]
    fn preset_materialization_commits_complete_dojo_sets_once() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let before = topology.revision();
        let first = Dojo::with_shell("first", PathBuf::from("/tmp"));
        let first_id = first.id;
        let second = Dojo::with_shell("second", PathBuf::from("/var/tmp"));
        let second_id = second.id;
        assert_eq!(
            topology
                .materialize_dojos_at(before, lair_id, Some("renamed".into()), vec![first, second],)
                .unwrap()
                .get(),
            before.get() + 1
        );
        let lair = topology.find_lair(lair_id).unwrap();
        assert_eq!(lair.name, "renamed");
        assert!(lair.dojos.iter().any(|dojo| dojo.id == first_id));
        assert!(lair.dojos.iter().any(|dojo| dojo.id == second_id));

        let unchanged = topology.clone();
        let duplicate = unchanged.find_dojo(first_id).unwrap().clone();
        assert_eq!(
            topology.materialize_dojos_at(topology.revision(), lair_id, None, vec![duplicate]),
            Err(TopologyError::DuplicateDojoId(first_id))
        );
        assert_eq!(topology, unchanged);

        let revision = topology.revision();
        let dojo = Dojo::with_shell("new", PathBuf::from("/tmp"));
        let dojo_id = dojo.id;
        let (new_lair_id, committed) = topology
            .materialize_lair_at(revision, "new-lair", vec![dojo])
            .unwrap();
        assert_eq!(committed.get(), revision.get() + 1);
        assert_eq!(
            topology.find_lair(new_lair_id).unwrap().dojos[0].id,
            dojo_id
        );
    }

    #[test]
    fn split_and_close_preserve_ids_and_commit_once() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.lairs[&lair_id].dojos[0].id;
        let target_id = topology.lairs[&lair_id].dojos[0]
            .root
            .find_splint_id_for_test();
        let inserted = Splint::shell(PathBuf::from("/var/tmp"));
        let inserted_id = inserted.id;

        assert_eq!(
            topology
                .split_splint(
                    target_id,
                    inserted,
                    Axis::Vertical,
                    SplitSide::First,
                    SplitRatio::new(400).unwrap(),
                )
                .unwrap()
                .get(),
            2
        );
        let LayoutNode::Branch {
            axis,
            ratio,
            first,
            second,
        } = &topology.lairs[&lair_id].dojos[0].root
        else {
            panic!("split did not create a branch");
        };
        assert_eq!((*axis, ratio.get()), (Axis::Vertical, 400));
        assert_eq!(first.find_splint(inserted_id).unwrap().id, inserted_id);
        assert_eq!(second.find_splint(target_id).unwrap().id, target_id);

        let unchanged = topology.clone();
        assert_eq!(
            topology.close_splint(target_id),
            Err(TopologyError::SplintStillLive(target_id))
        );
        assert_eq!(topology, unchanged);

        assert!(topology.set_splint_state(target_id, SplintState::Exited(0)));
        assert_eq!(topology.close_splint(target_id).unwrap().get(), 3);
        let dojo = topology.find_dojo(dojo_id).unwrap();
        assert_eq!(dojo.root.find_splint(inserted_id).unwrap().id, inserted_id);
        assert_eq!(dojo.default_focus, inserted_id);

        assert!(topology.set_splint_state(inserted_id, SplintState::Exited(0)));
        assert_eq!(topology.close_splint(inserted_id).unwrap().get(), 4);
        assert_eq!(topology.find_lair(lair_id).unwrap().dojos.len(), 0);
        assert_eq!(topology.lairs().count(), 1);
    }

    #[test]
    fn renames_pin_the_title_and_a_reset_restores_the_default() {
        let mut topology = Topology::new();
        let lair = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .clone();
        let id = lair.dojos[0].root.find_splint_id_for_test();
        assert!(topology.find_splint(id).unwrap().uses_default_title());

        let renamed = topology
            .rename_splint_at(topology.revision(), id, "editor")
            .unwrap();
        let splint = topology.find_splint(id).unwrap();
        assert_eq!((splint.title.as_str(), splint.title_set), ("editor", true));

        // Renaming to the default text pins it too.
        topology
            .rename_splint_at(renamed, id, crate::DEFAULT_SPLINT_TITLE)
            .unwrap();
        let splint = topology.find_splint(id).unwrap();
        assert!(splint.title_set && !splint.uses_default_title());

        let stale = renamed;
        let before = topology.clone();
        assert!(matches!(
            topology.reset_splint_title_at(stale, id),
            Err(TopologyError::StaleTopology { .. })
        ));
        assert_eq!(topology, before);

        let reset = topology
            .reset_splint_title_at(topology.revision(), id)
            .unwrap()
            .unwrap();
        assert!(reset > renamed);
        let splint = topology.find_splint(id).unwrap();
        assert_eq!(splint.title, crate::DEFAULT_SPLINT_TITLE);
        assert!(splint.uses_default_title());

        // A second reset has nothing to do and keeps the revision.
        let before = topology.clone();
        assert_eq!(topology.reset_splint_title_at(reset, id), Ok(None));
        assert_eq!(topology, before);
        let missing = SplintId::new();
        assert_eq!(
            topology.reset_splint_title_at(topology.revision(), missing),
            Err(TopologyError::SplintNotFound(missing))
        );
    }

    #[test]
    fn relaunch_updates_exited_leaf_without_advancing_topology() {
        let mut topology = Topology::new();
        let lair = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .clone();
        let id = lair.dojos[0].root.find_splint_id_for_test();
        let unchanged = topology.clone();
        assert_eq!(
            topology.commit_relaunch(id, PathBuf::from("/var/tmp"), vec!["echo".into()]),
            Err(TopologyError::SplintStillLive(id))
        );
        assert_eq!(topology, unchanged);

        assert!(topology.set_splint_state(id, SplintState::Exited(0)));
        let revision = topology.revision();
        topology
            .commit_relaunch(
                id,
                PathBuf::from("/var/tmp"),
                vec!["printf".into(), "ready".into()],
            )
            .unwrap();
        let splint = topology.find_splint(id).unwrap();
        assert_eq!(splint.cwd, PathBuf::from("/var/tmp"));
        assert_eq!(splint.command, vec!["printf", "ready"]);
        assert_eq!(splint.state, SplintState::Running);
        assert_eq!(topology.revision(), revision);
    }

    #[test]
    fn stale_revision_and_complete_tree_edits_are_transactional() {
        let mut topology = Topology::new();
        let lair = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .clone();
        let lair_id = lair.id;
        let dojo_id = lair.dojos[0].id;
        let first_id = lair.dojos[0].root.find_splint_id_for_test();
        let base = topology.revision();
        let second = Splint::shell(PathBuf::from("/tmp"));
        let second_id = second.id;
        topology
            .split_splint_at(
                base,
                first_id,
                second,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        let before = topology.clone();
        assert_eq!(
            topology.rename_splint_at(base, first_id, "stale"),
            Err(TopologyError::StaleTopology {
                expected: base,
                current: before.revision(),
            })
        );
        assert_eq!(topology, before);

        let revision = topology
            .set_split_ratio_at(
                topology.revision(),
                second_id,
                0,
                SplitRatio::new(650).unwrap(),
            )
            .unwrap();
        topology
            .rename_lair_at(revision, lair_id, "renamed")
            .unwrap();
        topology
            .rename_dojo_at(topology.revision(), dojo_id, "work")
            .unwrap();
        topology
            .set_dojo_default_focus_at(topology.revision(), dojo_id, second_id)
            .unwrap();
        assert_eq!(
            topology.find_dojo(dojo_id).unwrap().default_focus,
            second_id
        );
        let before = topology.clone();
        assert!(matches!(
            topology.set_dojo_default_focus_at(topology.revision(), dojo_id, SplintId::new()),
            Err(TopologyError::InvalidDojoDefaultFocus { .. })
        ));
        assert_eq!(topology, before);

        let extra = Dojo::with_shell("extra", PathBuf::from("/var/tmp"));
        let extra_id = extra.id;
        let extra_splint = extra.root.find_splint_id_for_test();
        topology
            .new_dojo_at(topology.revision(), lair_id, extra)
            .unwrap();
        assert_eq!(
            topology.close_dojo_at(topology.revision(), extra_id),
            Err(TopologyError::DojoStillLive(extra_id))
        );
        assert!(topology.set_splint_state(extra_splint, SplintState::Exited(0)));
        topology
            .close_dojo_at(topology.revision(), extra_id)
            .unwrap();
        assert!(topology.find_dojo(extra_id).is_none());
        assert_unique_valid_tree(&topology);

        // Termination removes a live Dojo, still at the expected revision only.
        let live = Dojo::with_shell("live", PathBuf::from("/var/tmp"));
        let live_id = live.id;
        topology
            .new_dojo_at(topology.revision(), lair_id, live)
            .unwrap();
        let stale = TopologyRevision::default();
        assert!(matches!(
            topology.terminate_dojo_at(stale, live_id),
            Err(TopologyError::StaleTopology { .. })
        ));
        let revision = topology.revision();
        let terminated = topology.terminate_dojo_at(revision, live_id).unwrap();
        assert!(terminated > revision);
        assert!(topology.find_dojo(live_id).is_none());
        assert_eq!(
            topology.terminate_dojo_at(terminated, live_id),
            Err(TopologyError::DojoNotFound(live_id))
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn deterministic_edit_sequence_preserves_tree_invariants() {
        let mut topology = Topology::new();
        let lair = topology
            .create_lair("random", PathBuf::from("/tmp"))
            .unwrap()
            .clone();
        let mut ids = vec![lair.dojos[0].root.find_splint_id_for_test()];
        let mut seed = 0x5eed_u64;
        for index in 0..64 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let target = ids[usize::try_from(seed).unwrap() % ids.len()];
            let splint = Splint::shell(PathBuf::from("/tmp"));
            ids.push(splint.id);
            let ratio = SplitRatio::new(u16::try_from(seed % 999 + 1).unwrap()).unwrap();
            topology
                .split_splint_at(
                    topology.revision(),
                    target,
                    splint,
                    if seed & 1 == 0 {
                        Axis::Horizontal
                    } else {
                        Axis::Vertical
                    },
                    if seed & 2 == 0 {
                        SplitSide::First
                    } else {
                        SplitSide::Second
                    },
                    ratio,
                )
                .unwrap();
            topology
                .rename_splint_at(topology.revision(), target, format!("pane-{index}"))
                .unwrap();
            assert_unique_valid_tree(&topology);
        }
    }

    #[test]
    fn failed_split_rolls_back_completely() {
        let mut topology = Topology::new();
        topology.create_lair("main", PathBuf::from("/tmp")).unwrap();
        let before = topology.clone();
        let missing = SplintId::new();

        assert_eq!(
            topology.split_splint(
                missing,
                Splint::shell(PathBuf::from("/tmp")),
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::SplintNotFound(missing))
        );
        assert_eq!(topology, before);
    }

    #[test]
    fn swap_splints_preserves_metadata_and_rejects_invalid_targets() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let first_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        let mut second = Splint::shell(PathBuf::from("/var/tmp"));
        second.title = "logs".into();
        second.title_set = true;
        second.command = vec!["tail".into(), "-f".into()];
        second.launch.columns = 120;
        second.launch.rows = 40;
        second.last_incarnation = Some(9);
        second.state = SplintState::Exited(7);
        let second_id = second.id;
        topology
            .split_splint_at(
                topology.revision(),
                first_id,
                second.clone(),
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(600).unwrap(),
            )
            .unwrap();
        assert!(topology.set_splint_state(first_id, SplintState::Running));
        assert!(topology.set_splint_last_incarnation(first_id, 3));
        let first_before = topology.find_splint(first_id).unwrap().clone();

        let rev = topology.revision();
        let swapped = topology.swap_splints_at(rev, first_id, second_id).unwrap();
        assert_eq!(swapped.get(), rev.get() + 1);

        let LayoutNode::Branch {
            ratio,
            first,
            second: second_node,
            ..
        } = &topology.find_dojo(dojo_id).unwrap().root
        else {
            panic!("expected branch");
        };
        assert_eq!(ratio.get(), 600);
        let LayoutNode::Leaf(left) = first.as_ref() else {
            panic!("expected leaf");
        };
        let LayoutNode::Leaf(right) = second_node.as_ref() else {
            panic!("expected leaf");
        };
        assert_eq!(*left, second);
        assert_eq!(*right, first_before);
        assert_eq!(topology.find_dojo(dojo_id).unwrap().default_focus, first_id);

        // Error cases leave topology unchanged.
        let other_dojo = Dojo::with_shell("other", PathBuf::from("/tmp"));
        let other_splint_id = other_dojo.default_focus;
        topology
            .new_dojo_at(topology.revision(), lair_id, other_dojo)
            .unwrap();
        let floating = Splint::shell(PathBuf::from("/tmp"));
        let floating_id = floating.id;
        topology
            .add_floating_splint_at(
                topology.revision(),
                dojo_id,
                floating,
                true,
                FloatingRect::default(),
            )
            .unwrap();

        let unchanged = topology.clone();
        assert!(matches!(
            topology.swap_splints_at(rev, first_id, second_id),
            Err(TopologyError::StaleTopology { .. })
        ));
        assert_eq!(
            topology.swap_splints_at(topology.revision(), first_id, first_id),
            Err(TopologyError::SameSplint(first_id))
        );
        assert_eq!(
            topology.swap_splints_at(topology.revision(), first_id, other_splint_id),
            Err(TopologyError::SplintsInDifferentDojos {
                first: first_id,
                second: other_splint_id,
            })
        );
        assert_eq!(
            topology.swap_splints_at(topology.revision(), first_id, floating_id),
            Err(TopologyError::SplintIsFloating(floating_id))
        );
        let missing = SplintId::new();
        assert_eq!(
            topology.swap_splints_at(topology.revision(), missing, first_id),
            Err(TopologyError::SplintNotFound(missing))
        );
        assert_eq!(topology, unchanged);
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn rotate_and_equalize_are_revision_checked_and_atomic() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let a_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        // Single-pane Dojo: rotate and equalize are clean no-ops that advance revision.
        let before = topology.revision();
        let rev = topology
            .rotate_dojo_at(before, dojo_id, RotateDirection::Forward)
            .unwrap();
        let rev = topology.equalize_dojo_at(rev, dojo_id).unwrap();
        assert_eq!(rev.get(), before.get() + 2);

        let b = Splint::shell(PathBuf::from("/tmp"));
        let b_id = b.id;
        let c = Splint::shell(PathBuf::from("/tmp"));
        let c_id = c.id;
        topology
            .split_splint_at(
                topology.revision(),
                a_id,
                b,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(800).unwrap(),
            )
            .unwrap();
        topology
            .split_splint_at(
                topology.revision(),
                b_id,
                c,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(200).unwrap(),
            )
            .unwrap();

        let stale = TopologyRevision::default();
        let snapshot = topology.clone();
        assert!(matches!(
            topology.rotate_dojo_at(stale, dojo_id, RotateDirection::Forward),
            Err(TopologyError::StaleTopology { .. })
        ));
        assert!(matches!(
            topology.equalize_dojo_at(stale, dojo_id),
            Err(TopologyError::StaleTopology { .. })
        ));
        assert_eq!(topology, snapshot);

        topology
            .equalize_dojo_at(topology.revision(), dojo_id)
            .unwrap();
        let LayoutNode::Branch {
            ratio: outer,
            second,
            ..
        } = &topology.find_dojo(dojo_id).unwrap().root
        else {
            panic!("expected outer branch");
        };
        assert_eq!(outer.get(), 333);
        let LayoutNode::Branch { ratio: inner, .. } = second.as_ref() else {
            panic!("expected inner branch");
        };
        assert_eq!(inner.get(), 500);

        topology
            .rotate_dojo_at(topology.revision(), dojo_id, RotateDirection::Forward)
            .unwrap();
        assert_eq!(
            collect_leaf_ids(&topology.find_dojo(dojo_id).unwrap().root),
            [c_id, a_id, b_id]
        );
        topology
            .rotate_dojo_at(topology.revision(), dojo_id, RotateDirection::Backward)
            .unwrap();
        assert_eq!(
            collect_leaf_ids(&topology.find_dojo(dojo_id).unwrap().root),
            [a_id, b_id, c_id]
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn transpose_split_flips_immediate_parent_and_rejects_invalid_targets() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let a_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        let before = topology.clone();
        assert_eq!(
            topology.transpose_split_at(topology.revision(), a_id),
            Err(TopologyError::SplintHasNoParent(a_id))
        );
        assert_eq!(topology, before);

        let b = Splint::shell(PathBuf::from("/tmp"));
        let b_id = b.id;
        let c = Splint::shell(PathBuf::from("/tmp"));
        let c_id = c.id;
        topology
            .split_splint_at(
                topology.revision(),
                a_id,
                b,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        topology
            .split_splint_at(
                topology.revision(),
                b_id,
                c,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();

        let floating = Splint::shell(PathBuf::from("/tmp"));
        let floating_id = floating.id;
        topology
            .add_floating_splint_at(
                topology.revision(),
                dojo_id,
                floating,
                true,
                FloatingRect::default(),
            )
            .unwrap();

        let snapshot = topology.clone();
        assert!(matches!(
            topology.transpose_split_at(TopologyRevision::default(), c_id),
            Err(TopologyError::StaleTopology { .. })
        ));
        assert_eq!(
            topology.transpose_split_at(topology.revision(), floating_id),
            Err(TopologyError::SplintIsFloating(floating_id))
        );
        assert_eq!(topology, snapshot);

        topology
            .transpose_split_at(topology.revision(), c_id)
            .unwrap();
        let LayoutNode::Branch {
            axis: outer_axis,
            second,
            ..
        } = &topology.find_dojo(dojo_id).unwrap().root
        else {
            panic!("expected outer branch");
        };
        assert_eq!(*outer_axis, Axis::Horizontal);
        let LayoutNode::Branch {
            axis: inner_axis, ..
        } = second.as_ref()
        else {
            panic!("expected inner branch");
        };
        assert_eq!(*inner_axis, Axis::Vertical);
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn break_splint_to_dojo_preserves_identity_and_enforces_limits() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let first_dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let first_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        // Single-splint Dojo cannot break.
        let before = topology.clone();
        assert_eq!(
            topology.break_splint_to_dojo_at(topology.revision(), first_id, None),
            Err(TopologyError::CannotBreakOnlySplint(first_id))
        );
        assert_eq!(topology, before);

        let mut moved = Splint::shell(PathBuf::from("/var/tmp"));
        moved.title = "worker".into();
        moved.title_set = true;
        moved.command = vec!["htop".into()];
        moved.last_incarnation = Some(42);
        moved.state = SplintState::Running;
        let moved_id = moved.id;
        topology
            .split_splint_at(
                topology.revision(),
                first_id,
                moved.clone(),
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        topology
            .set_dojo_default_focus_at(topology.revision(), first_dojo_id, moved_id)
            .unwrap();

        let (new_dojo_id, rev) = topology
            .break_splint_to_dojo_at(topology.revision(), moved_id, None)
            .unwrap();
        assert_eq!(rev, topology.revision());
        assert_eq!(topology.find_lair(lair_id).unwrap().dojos.len(), 2);

        let source_dojo = topology.find_dojo(first_dojo_id).unwrap();
        assert_eq!(source_dojo.root.splint_count(), 1);
        assert_eq!(source_dojo.default_focus, first_id);

        let broken_dojo = topology.find_dojo(new_dojo_id).unwrap();
        assert_eq!(broken_dojo.name, "Dojo 2");
        assert_eq!(broken_dojo.default_focus, moved_id);
        assert_eq!(broken_dojo.root, LayoutNode::Leaf(moved));

        // Document byte capacity limit rejects break cleanly without mutation.
        let mut tight = Topology::new();
        let tight_lair_id = tight
            .create_lair("tight", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let tight_first = tight.find_lair(tight_lair_id).unwrap().dojos[0].default_focus;
        let tight_second = Splint::shell(PathBuf::from("/tmp"));
        let tight_second_id = tight_second.id;
        tight
            .split_splint_at(
                tight.revision(),
                tight_first,
                tight_second,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        let current_len = TopologyDocument::from_topology(&tight)
            .unwrap()
            .encode()
            .unwrap()
            .len();
        let padding = crate::MAX_TOPOLOGY_DOCUMENT_BYTES - current_len;
        tight.find_splint_mut(tight_first).unwrap().cwd =
            PathBuf::from(format!("/tmp{}", "a".repeat(padding)));
        let before_tight = tight.clone();
        assert_eq!(
            tight.break_splint_to_dojo_at(
                tight.revision(),
                tight_second_id,
                Some("overflow".into())
            ),
            Err(TopologyError::DocumentTooLarge)
        );
        assert_eq!(tight, before_tight);
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn join_splint_into_dojo_handles_cross_dojo_and_same_dojo_moves() {
        let mut topology = Topology::new();
        let lair_a = topology
            .create_lair("lair-a", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let lair_b = topology
            .create_lair("lair-b", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_1 = topology.find_lair(lair_a).unwrap().dojos[0].id;
        let s1 = topology.find_lair(lair_a).unwrap().dojos[0].default_focus;
        let other_lair_splint = topology.find_lair(lair_b).unwrap().dojos[0].default_focus;

        let dojo_2_struct = Dojo::with_shell("Dojo 2", PathBuf::from("/var/tmp"));
        let dojo_2 = dojo_2_struct.id;
        let s2 = dojo_2_struct.default_focus;
        topology
            .new_dojo_at(topology.revision(), lair_a, dojo_2_struct)
            .unwrap();
        assert!(topology.set_splint_last_incarnation(s2, 17));
        assert!(topology.set_splint_state(s2, SplintState::Running));

        // Reject self-join and cross-Lair join atomically.
        let before = topology.clone();
        assert_eq!(
            topology.join_splint_into_dojo_at(
                topology.revision(),
                s1,
                s1,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::SameSplint(s1))
        );
        assert_eq!(
            topology.join_splint_into_dojo_at(
                topology.revision(),
                s1,
                other_lair_splint,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::SplintsInDifferentLairs {
                source_splint: s1,
                target_splint: other_lair_splint,
            })
        );
        assert_eq!(topology, before);

        // If a single-pane source Dojo still owns floating Splints, reject joining it away.
        let float_pane = Splint::shell(PathBuf::from("/tmp"));
        let float_id = float_pane.id;
        topology
            .add_floating_splint_at(
                topology.revision(),
                dojo_2,
                float_pane,
                true,
                FloatingRect::default(),
            )
            .unwrap();
        let before = topology.clone();
        assert_eq!(
            topology.join_splint_into_dojo_at(
                topology.revision(),
                s2,
                s1,
                Axis::Vertical,
                SplitSide::Second,
                SplitRatio::new(400).unwrap(),
            ),
            Err(TopologyError::DojoHasFloatingSplints(dojo_2))
        );
        assert_eq!(topology, before);

        // Close the floating pane, then join s2 into dojo_1 -> dojo_2 is removed cleanly.
        assert!(topology.set_splint_state(float_id, SplintState::Exited(0)));
        topology
            .close_floating_splint_at(topology.revision(), float_id)
            .unwrap();
        let s2_before = topology.find_splint(s2).unwrap().clone();
        topology
            .join_splint_into_dojo_at(
                topology.revision(),
                s2,
                s1,
                Axis::Vertical,
                SplitSide::First,
                SplitRatio::new(400).unwrap(),
            )
            .unwrap();
        assert!(topology.find_dojo(dojo_2).is_none());
        assert_eq!(topology.find_lair(lair_a).unwrap().dojos.len(), 1);
        assert_eq!(topology.find_splint(s2).unwrap(), &s2_before);
        assert_eq!(
            collect_leaf_ids(&topology.find_dojo(dojo_1).unwrap().root),
            [s2, s1]
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn join_splint_handles_lower_index_removal_and_same_dojo_reparenting() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("lair", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_1 = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let s1 = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        let dojo_2_struct = Dojo::with_shell("Dojo 2", PathBuf::from("/tmp"));
        let dojo_2 = dojo_2_struct.id;
        let s2 = dojo_2_struct.default_focus;
        topology
            .new_dojo_at(topology.revision(), lair_id, dojo_2_struct)
            .unwrap();

        // Removing source Dojo at index 0 shifts target Dojo from index 1 to 0.
        topology
            .join_splint_into_dojo_at(
                topology.revision(),
                s1,
                s2,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        assert!(topology.find_dojo(dojo_1).is_none());
        assert_eq!(
            collect_leaf_ids(&topology.find_dojo(dojo_2).unwrap().root),
            [s2, s1]
        );

        // Same-Dojo reparenting moves s1 to First side of s2 along Vertical.
        topology
            .join_splint_into_dojo_at(
                topology.revision(),
                s1,
                s2,
                Axis::Vertical,
                SplitSide::First,
                SplitRatio::new(300).unwrap(),
            )
            .unwrap();
        assert_eq!(
            collect_leaf_ids(&topology.find_dojo(dojo_2).unwrap().root),
            [s1, s2]
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn join_splint_into_dojo_enforces_depth_and_combined_splint_limits() {
        let mut deep = Topology::new();
        let deep_lair = deep.create_lair("deep", PathBuf::from("/tmp")).unwrap().id;
        let mut leaf = deep.find_lair(deep_lair).unwrap().dojos[0].default_focus;
        let deep_dojo = deep.find_lair(deep_lair).unwrap().dojos[0].id;
        for _ in 1..MAX_LAYOUT_DEPTH {
            let next = Splint::shell(PathBuf::from("/tmp"));
            let next_id = next.id;
            deep.split_splint_at(
                deep.revision(),
                leaf,
                next,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
            leaf = next_id;
        }
        let donor = Dojo::with_shell("donor", PathBuf::from("/tmp"));
        let donor_splint = donor.default_focus;
        deep.new_dojo_at(deep.revision(), deep_lair, donor).unwrap();
        let before_deep = deep.clone();
        assert_eq!(
            deep.join_splint_into_dojo_at(
                deep.revision(),
                donor_splint,
                leaf,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::LayoutTooDeep {
                dojo_id: deep_dojo,
                max_depth: MAX_LAYOUT_DEPTH,
            })
        );
        assert_eq!(deep, before_deep);

        let mut full = Topology::new();
        let full_lair = full.create_lair("full", PathBuf::from("/tmp")).unwrap().id;
        let full_dojo = full.find_lair(full_lair).unwrap().dojos[0].id;
        let root_id = full.find_lair(full_lair).unwrap().dojos[0].default_focus;
        let mut queue = std::collections::VecDeque::from([root_id]);
        for _ in 1..(MAX_SPLINTS_PER_DOJO - 1) {
            let target = queue.pop_front().unwrap();
            let pane = Splint::shell(PathBuf::from("/tmp"));
            queue.extend([target, pane.id]);
            full.split_splint_at(
                full.revision(),
                target,
                pane,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            )
            .unwrap();
        }
        full.add_floating_splint_at(
            full.revision(),
            full_dojo,
            Splint::shell(PathBuf::from("/tmp")),
            true,
            FloatingRect::default(),
        )
        .unwrap();
        let donor = Dojo::with_shell("donor", PathBuf::from("/tmp"));
        let donor_splint = donor.default_focus;
        full.new_dojo_at(full.revision(), full_lair, donor).unwrap();
        let before_full = full.clone();
        assert_eq!(
            full.join_splint_into_dojo_at(
                full.revision(),
                donor_splint,
                root_id,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::DojoSplintLimitReached {
                dojo_id: full_dojo,
                limit: MAX_SPLINTS_PER_DOJO,
            })
        );
        assert_eq!(full, before_full);
    }

    #[test]
    fn floating_splints_support_lifecycle_caps_and_uniqueness() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let tiled_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;

        let rect = FloatingRect::new(50, 100, 900, 800).unwrap();
        let float_pane = Splint::shell(PathBuf::from("/tmp"));
        let float_id = float_pane.id;
        topology
            .add_floating_splint_at(topology.revision(), dojo_id, float_pane, true, rect)
            .unwrap();

        assert_eq!(topology.floating_splints(dojo_id).len(), 1);
        assert_eq!(topology.find_floating_splint(float_id).unwrap().0, dojo_id);
        assert_eq!(topology.find_splint(float_id).unwrap().id, float_id);

        // Mutations via find_splint_mut work identically on floating Splints.
        topology
            .rename_splint_at(topology.revision(), float_id, "scratch")
            .unwrap();
        assert_eq!(topology.find_splint(float_id).unwrap().title, "scratch");
        assert!(topology.set_splint_last_incarnation(float_id, 5));
        assert!(topology.set_splint_dimensions(float_id, 100, 30));
        assert!(topology.set_splint_state(float_id, SplintState::Exited(0)));
        topology
            .commit_relaunch(float_id, PathBuf::from("/var/tmp"), vec!["sh".into()])
            .unwrap();
        assert_eq!(
            topology.find_splint(float_id).unwrap().state,
            SplintState::Running
        );

        // Toggle visibility and update rect.
        let (rev, visible) = topology
            .toggle_floating_splint_at(topology.revision(), float_id)
            .unwrap();
        assert!(!visible);
        let new_rect = FloatingRect::new(10, 20, 500, 400).unwrap();
        topology
            .set_floating_rect_at(rev, float_id, new_rect)
            .unwrap();
        assert_eq!(
            topology.find_floating_splint(float_id).unwrap().1.rect,
            new_rect
        );

        // Reject floating operations on tiled Splints and tiled operations on floating Splints.
        assert_eq!(
            topology.toggle_floating_splint_at(topology.revision(), tiled_id),
            Err(TopologyError::SplintNotFloating(tiled_id))
        );
        assert_eq!(
            topology.set_floating_rect_at(topology.revision(), tiled_id, new_rect),
            Err(TopologyError::SplintNotFloating(tiled_id))
        );
        assert_eq!(
            topology.split_splint_at(
                topology.revision(),
                float_id,
                Splint::shell(PathBuf::from("/tmp")),
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::SplintIsFloating(float_id))
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn floating_splints_enforce_uniqueness_and_per_dojo_cap() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let tiled_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;
        let rect = FloatingRect::default();

        let float_pane = Splint::shell(PathBuf::from("/tmp"));
        let float_id = float_pane.id;
        topology
            .add_floating_splint_at(topology.revision(), dojo_id, float_pane, true, rect)
            .unwrap();

        // Global SplintId uniqueness across tiled and floating.
        let dup_tiled = topology.find_splint(tiled_id).unwrap().clone();
        assert_eq!(
            topology.add_floating_splint_at(topology.revision(), dojo_id, dup_tiled, true, rect),
            Err(TopologyError::DuplicateSplintId(tiled_id))
        );
        let dup_float = topology.find_splint(float_id).unwrap().clone();
        assert_eq!(
            topology.split_splint_at(
                topology.revision(),
                tiled_id,
                dup_float,
                Axis::Horizontal,
                SplitSide::Second,
                SplitRatio::new(500).unwrap(),
            ),
            Err(TopologyError::DuplicateSplintId(float_id))
        );

        // Enforce strict per-Dojo floating cap (MAX_FLOATING_SPLINTS_PER_DOJO = 8).
        for _ in 1..MAX_FLOATING_SPLINTS_PER_DOJO {
            topology
                .add_floating_splint_at(
                    topology.revision(),
                    dojo_id,
                    Splint::shell(PathBuf::from("/tmp")),
                    false,
                    rect,
                )
                .unwrap();
        }
        assert_eq!(
            topology.add_floating_splint_at(
                topology.revision(),
                dojo_id,
                Splint::shell(PathBuf::from("/tmp")),
                true,
                rect,
            ),
            Err(TopologyError::TooManyFloatingSplints {
                dojo_id,
                limit: MAX_FLOATING_SPLINTS_PER_DOJO,
            })
        );
        assert_unique_valid_tree(&topology);
    }

    #[test]
    fn floating_splints_are_cleaned_up_across_every_removal_and_retention_path() {
        let mut topology = Topology::new();
        let lair_id = topology
            .create_lair("main", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dojo_id = topology.find_lair(lair_id).unwrap().dojos[0].id;
        let tiled_id = topology.find_lair(lair_id).unwrap().dojos[0].default_focus;
        let rect = FloatingRect::default();

        let first = Splint::shell(PathBuf::from("/tmp"));
        let first_id = first.id;
        let second = Splint::shell(PathBuf::from("/tmp"));
        let second_id = second.id;
        let third = Splint::shell(PathBuf::from("/tmp"));
        let third_id = third.id;
        for pane in [first, second, third] {
            topology
                .add_floating_splint_at(topology.revision(), dojo_id, pane, true, rect)
                .unwrap();
        }

        // close_floating_splint_at rejects live Splint and removes exited Splint.
        assert_eq!(
            topology.close_floating_splint_at(topology.revision(), first_id),
            Err(TopologyError::SplintStillLive(first_id))
        );
        assert!(topology.set_splint_state(first_id, SplintState::Exited(0)));
        topology
            .close_floating_splint_at(topology.revision(), first_id)
            .unwrap();
        assert!(topology.find_splint(first_id).is_none());

        // close_splint_at also closes exited floating Splints.
        assert!(topology.set_splint_state(second_id, SplintState::Exited(0)));
        topology
            .close_splint_at(topology.revision(), second_id)
            .unwrap();
        assert!(topology.find_splint(second_id).is_none());

        // close_dojo_at and close_splint_at refuse removing a Dojo with live floating Splints.
        assert!(topology.set_splint_state(tiled_id, SplintState::Exited(0)));
        assert_eq!(
            topology.close_dojo_at(topology.revision(), dojo_id),
            Err(TopologyError::DojoStillLive(dojo_id))
        );
        assert_eq!(
            topology.close_splint_at(topology.revision(), tiled_id),
            Err(TopologyError::DojoStillLive(dojo_id))
        );

        // terminate_dojo_at removes Dojo and cleans up all live floating Splints.
        let live_dojo = Dojo::with_shell("live", PathBuf::from("/tmp"));
        let live_dojo_id = live_dojo.id;
        topology
            .new_dojo_at(topology.revision(), lair_id, live_dojo)
            .unwrap();
        let live_float = Splint::shell(PathBuf::from("/tmp"));
        let live_float_id = live_float.id;
        topology
            .add_floating_splint_at(topology.revision(), live_dojo_id, live_float, true, rect)
            .unwrap();
        topology
            .terminate_dojo_at(topology.revision(), live_dojo_id)
            .unwrap();
        assert!(topology.find_splint(live_float_id).is_none());
        assert_eq!(topology.floating_splints(live_dojo_id).len(), 0);

        // close_dojo_at succeeds once all floating Splints are exited and leaves no orphans.
        assert!(topology.set_splint_state(third_id, SplintState::Exited(0)));
        let revision = topology.revision();
        assert_eq!(
            topology.close_splint_at(revision, tiled_id),
            Err(TopologyError::DojoHasFloatingSplints(dojo_id))
        );
        assert_eq!(topology.revision(), revision);
        assert!(topology.find_splint(third_id).is_some());
        assert!(topology.find_splint(tiled_id).is_some());
        topology
            .close_dojo_at(topology.revision(), dojo_id)
            .unwrap();
        assert_eq!(topology.floating_splints(dojo_id).len(), 0);
        assert!(topology.find_splint(third_id).is_none());
    }

    #[test]
    fn retaining_removing_and_terminating_lairs_prune_their_floating_splints() {
        let mut topology = Topology::new();
        let rect = FloatingRect::default();
        let kept = topology
            .create_lair("kept", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let dropped = topology
            .create_lair("dropped", PathBuf::from("/tmp"))
            .unwrap()
            .id;
        let kept_dojo = topology.find_lair(kept).unwrap().dojos[0].id;
        let dropped_dojo = topology.find_lair(dropped).unwrap().dojos[0].id;
        let kept_float = Splint::shell(PathBuf::from("/tmp"));
        let kept_float_id = kept_float.id;
        let dropped_float = Splint::shell(PathBuf::from("/tmp"));
        let dropped_float_id = dropped_float.id;
        topology
            .add_floating_splint_at(topology.revision(), kept_dojo, kept_float, true, rect)
            .unwrap();
        topology
            .add_floating_splint_at(topology.revision(), dropped_dojo, dropped_float, true, rect)
            .unwrap();

        let view = topology.clone().retaining_lairs(|id| id == kept);
        assert!(view.find_splint(kept_float_id).is_some());
        assert!(view.find_splint(dropped_float_id).is_none());
        assert_unique_valid_tree(&view);

        topology
            .terminate_lair_at(topology.revision(), dropped)
            .unwrap();
        assert!(topology.find_splint(dropped_float_id).is_none());
        assert_unique_valid_tree(&topology);

        assert!(topology.remove_lair(kept).is_some());
        assert!(topology.find_splint(kept_float_id).is_none());
        assert_unique_valid_tree(&topology);
    }

    fn collect_leaf_ids(node: &LayoutNode) -> Vec<SplintId> {
        match node {
            LayoutNode::Leaf(splint) => vec![splint.id],
            LayoutNode::Branch { first, second, .. } => {
                let mut ids = collect_leaf_ids(first);
                ids.extend(collect_leaf_ids(second));
                ids
            }
        }
    }

    fn assert_unique_valid_tree(topology: &Topology) {
        fn visit(node: &LayoutNode, ids: &mut HashSet<SplintId>) {
            match node {
                LayoutNode::Leaf(splint) => assert!(ids.insert(splint.id)),
                LayoutNode::Branch {
                    ratio,
                    first,
                    second,
                    ..
                } => {
                    assert!((SplitRatio::MIN..=SplitRatio::MAX).contains(&ratio.get()));
                    visit(first, ids);
                    visit(second, ids);
                }
            }
        }
        let mut lair_ids = HashSet::new();
        let mut dojo_ids = HashSet::new();
        let mut splint_ids = HashSet::new();
        for lair in topology.lairs() {
            assert!(lair_ids.insert(lair.id));
            for dojo in &lair.dojos {
                assert!(dojo_ids.insert(dojo.id));
                assert!(dojo.root.find_splint(dojo.default_focus).is_some());
                visit(&dojo.root, &mut splint_ids);
            }
        }
        for (dojo_id, entries) in &topology.floating {
            assert!(dojo_ids.contains(dojo_id));
            assert_ne!(entries.len(), 0);
            assert!(entries.len() <= MAX_FLOATING_SPLINTS_PER_DOJO);
            for entry in entries {
                assert!(splint_ids.insert(entry.splint.id));
            }
        }
    }

    trait TestLayoutExt {
        fn find_splint_id_for_test(&self) -> SplintId;
    }

    impl TestLayoutExt for LayoutNode {
        fn find_splint_id_for_test(&self) -> SplintId {
            match self {
                Self::Leaf(splint) => splint.id,
                Self::Branch { first, .. } => first.find_splint_id_for_test(),
            }
        }
    }
}
