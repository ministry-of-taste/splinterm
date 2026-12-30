use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Stable identity for a terminal surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SplintId(Uuid);

impl SplintId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SplintId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SplintId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for SplintId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    Horizontal,
    Vertical,
}

impl Axis {
    #[must_use]
    pub const fn transpose(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

/// Direction in which tiled leaf Splints rotate through a Dojo's layout slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotateDirection {
    /// Shifts each leaf forward by one slot in pre-order traversal, wrapping
    /// the last leaf into the first slot.
    Forward,
    /// Shifts each leaf backward by one slot in pre-order traversal, wrapping
    /// the first leaf into the last slot.
    Backward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitSide {
    First,
    Second,
}

/// Validation failure when constructing a [`FloatingRect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FloatingRectError {
    #[error("floating Splint width and height must be in 1..=1000 thousandths")]
    ZeroDimension,
    #[error("floating Splint coordinates exceed 1000 thousandths bounds")]
    OutOfBounds,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FloatingRectRecord {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

/// Normalized bounded rectangle for a floating Splint in thousandths of a Dojo
/// viewport (`0..=1000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FloatingRectRecord", into = "FloatingRectRecord")]
pub struct FloatingRect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

impl FloatingRect {
    pub const MIN_SIZE: u16 = 1;
    pub const SCALE: u16 = 1000;

    /// Creates a normalized floating rectangle with `width >= 1`, `height >= 1`,
    /// `x + width <= 1000`, and `y + height <= 1000`.
    ///
    /// # Errors
    ///
    /// Returns [`FloatingRectError::ZeroDimension`] if `width` or `height` is zero,
    /// or [`FloatingRectError::OutOfBounds`] if the rectangle extends past `1000`.
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Result<Self, FloatingRectError> {
        if width < Self::MIN_SIZE || height < Self::MIN_SIZE {
            return Err(FloatingRectError::ZeroDimension);
        }
        let Some(right) = x.checked_add(width) else {
            return Err(FloatingRectError::OutOfBounds);
        };
        let Some(bottom) = y.checked_add(height) else {
            return Err(FloatingRectError::OutOfBounds);
        };
        if right > Self::SCALE || bottom > Self::SCALE {
            return Err(FloatingRectError::OutOfBounds);
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    #[must_use]
    pub const fn x(self) -> u16 {
        self.x
    }

    #[must_use]
    pub const fn y(self) -> u16 {
        self.y
    }

    #[must_use]
    pub const fn width(self) -> u16 {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> u16 {
        self.height
    }
}

impl Default for FloatingRect {
    fn default() -> Self {
        Self {
            x: 100,
            y: 150,
            width: 800,
            height: 700,
        }
    }
}

impl TryFrom<FloatingRectRecord> for FloatingRect {
    type Error = FloatingRectError;

    fn try_from(record: FloatingRectRecord) -> Result<Self, Self::Error> {
        Self::new(record.x, record.y, record.width, record.height)
    }
}

impl From<FloatingRect> for FloatingRectRecord {
    fn from(rect: FloatingRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

/// A bounded floating / scratchpad Splint associated with a Dojo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloatingSplint {
    pub splint: Splint,
    pub visible: bool,
    pub rect: FloatingRect,
}

impl FloatingSplint {
    #[must_use]
    pub const fn new(splint: Splint, visible: bool, rect: FloatingRect) -> Self {
        Self {
            splint,
            visible,
            rect,
        }
    }
}

/// Fixed share assigned to the first child of a branch, in thousandths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct SplitRatio(u16);

impl SplitRatio {
    pub const MIN: u16 = 1;
    pub const MAX: u16 = 999;

    /// Creates a ratio in the inclusive range 1..=999.
    ///
    /// # Errors
    ///
    /// Returns the supplied value when it cannot leave space for both children.
    pub const fn new(value: u16) -> Result<Self, u16> {
        if value >= Self::MIN && value <= Self::MAX {
            Ok(Self(value))
        } else {
            Err(value)
        }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for SplitRatio {
    type Error = u16;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SplitRatio> for u16 {
    fn from(value: SplitRatio) -> Self {
        value.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplintState {
    Starting,
    Running,
    Exited(i32),
}

/// Durable launch policy and last known terminal geometry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SplintLaunchMetadata {
    pub shell: Option<String>,
    pub login_shell: bool,
    pub scrollback_lines: usize,
    pub columns: u16,
    pub rows: u16,
    pub relaunch_on_restore: bool,
}

impl Default for SplintLaunchMetadata {
    fn default() -> Self {
        Self {
            shell: None,
            login_shell: false,
            scrollback_lines: 10_000,
            columns: 80,
            rows: 24,
            relaunch_on_restore: false,
        }
    }
}

/// The title every new Splint starts with. While a Splint keeps it unset
/// ([`Splint::title_set`] is false), windows may show its foreground app's
/// name instead.
pub const DEFAULT_SPLINT_TITLE: &str = "shell";

/// One terminal surface, eventually backed by a daemon-owned PTY.
///
/// `title_set` records whether a person, an agent, or a preset named the
/// Splint. It is serialized only when it cannot be inferred: a Splint named
/// the literal default title on purpose. Without the field a Splint is named
/// exactly when its title differs from [`DEFAULT_SPLINT_TITLE`], which is also
/// how Splints saved before the field existed load.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "SplintRecord")]
pub struct Splint {
    pub id: SplintId,
    pub title: String,
    /// Whether the title was set by a rename or a preset rather than left as
    /// the default. Always true when `title` is not the default.
    pub title_set: bool,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub launch: Box<SplintLaunchMetadata>,
    pub last_incarnation: Option<u64>,
    pub state: SplintState,
}

impl Splint {
    #[must_use]
    pub fn shell(cwd: PathBuf) -> Self {
        Self {
            id: SplintId::new(),
            title: DEFAULT_SPLINT_TITLE.into(),
            title_set: false,
            cwd,
            command: Vec::new(),
            launch: Box::new(SplintLaunchMetadata::default()),
            last_incarnation: None,
            state: SplintState::Starting,
        }
    }

    /// Whether the title is the default and nobody set it, so a window may
    /// show the foreground app's name in its place.
    #[must_use]
    pub fn uses_default_title(&self) -> bool {
        !self.title_set && self.title == DEFAULT_SPLINT_TITLE
    }
}

/// The serialized form of [`Splint`].
#[derive(Deserialize)]
struct SplintRecord {
    id: SplintId,
    title: String,
    cwd: PathBuf,
    command: Vec<String>,
    #[serde(default)]
    launch: Box<SplintLaunchMetadata>,
    #[serde(default)]
    last_incarnation: Option<u64>,
    state: SplintState,
    #[serde(default)]
    title_set: Option<bool>,
}

impl From<SplintRecord> for Splint {
    fn from(record: SplintRecord) -> Self {
        let title_set = record.title_set.unwrap_or(false) || record.title != DEFAULT_SPLINT_TITLE;
        Self {
            id: record.id,
            title: record.title,
            title_set,
            cwd: record.cwd,
            command: record.command,
            launch: record.launch,
            last_incarnation: record.last_incarnation,
            state: record.state,
        }
    }
}

impl Serialize for Splint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct SplintRecordRef<'a> {
            id: SplintId,
            title: &'a str,
            cwd: &'a PathBuf,
            command: &'a [String],
            launch: &'a SplintLaunchMetadata,
            last_incarnation: Option<u64>,
            state: SplintState,
            #[serde(skip_serializing_if = "Option::is_none")]
            title_set: Option<bool>,
        }
        SplintRecordRef {
            id: self.id,
            title: &self.title,
            cwd: &self.cwd,
            command: &self.command,
            launch: &self.launch,
            last_incarnation: self.last_incarnation,
            state: self.state,
            // Present only when the title alone cannot say it was set.
            title_set: (self.title_set && self.title == DEFAULT_SPLINT_TITLE).then_some(true),
        }
        .serialize(serializer)
    }
}

/// Binary layout tree used to arrange Splints inside a Dojo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutNode {
    Leaf(Splint),
    Branch {
        axis: Axis,
        ratio: SplitRatio,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl LayoutNode {
    #[must_use]
    pub const fn splint_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch { first, second, .. } => first.splint_count() + second.splint_count(),
        }
    }

    #[must_use]
    pub fn find_splint(&self, id: SplintId) -> Option<&Splint> {
        match self {
            Self::Leaf(splint) => (splint.id == id).then_some(splint),
            Self::Branch { first, second, .. } => {
                first.find_splint(id).or_else(|| second.find_splint(id))
            }
        }
    }

    pub fn find_splint_mut(&mut self, id: SplintId) -> Option<&mut Splint> {
        match self {
            Self::Leaf(splint) => (splint.id == id).then_some(splint),
            Self::Branch { first, second, .. } => first
                .find_splint_mut(id)
                .or_else(|| second.find_splint_mut(id)),
        }
    }

    #[must_use]
    pub const fn first_splint_id(&self) -> SplintId {
        match self {
            Self::Leaf(splint) => splint.id,
            Self::Branch { first, .. } => first.first_splint_id(),
        }
    }

    pub(crate) fn split(
        &mut self,
        target: SplintId,
        new_splint: Splint,
        axis: Axis,
        side: SplitSide,
        ratio: SplitRatio,
    ) -> bool {
        match self {
            Self::Leaf(splint) if splint.id == target => {
                let target = Self::Leaf(splint.clone());
                let inserted = Self::Leaf(new_splint);
                let (first, second) = match side {
                    SplitSide::First => (inserted, target),
                    SplitSide::Second => (target, inserted),
                };
                *self = Self::Branch {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Branch { first, second, .. } => {
                if first.find_splint(target).is_some() {
                    first.split(target, new_splint, axis, side, ratio)
                } else {
                    second.split(target, new_splint, axis, side, ratio)
                }
            }
        }
    }

    #[must_use]
    pub const fn max_depth(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch { first, second, .. } => {
                let first_depth = first.max_depth();
                let second_depth = second.max_depth();
                1 + if first_depth >= second_depth {
                    first_depth
                } else {
                    second_depth
                }
            }
        }
    }

    #[must_use]
    pub(crate) fn depth_of(&self, target: SplintId) -> Option<usize> {
        match self {
            Self::Leaf(splint) => (splint.id == target).then_some(1),
            Self::Branch { first, second, .. } => first
                .depth_of(target)
                .or_else(|| second.depth_of(target))
                .map(|depth| depth + 1),
        }
    }

    pub(crate) fn swap_splints(&mut self, a: SplintId, b: SplintId) -> bool {
        if a == b {
            return false;
        }
        match self {
            Self::Leaf(_) => false,
            Self::Branch { first, second, .. } => {
                let a_in_first = first.find_splint(a).is_some();
                let b_in_first = first.find_splint(b).is_some();
                match (a_in_first, b_in_first) {
                    (true, true) => first.swap_splints(a, b),
                    (false, false) => second.swap_splints(a, b),
                    (true, false) => {
                        if let (Some(left), Some(right)) =
                            (first.find_splint_mut(a), second.find_splint_mut(b))
                        {
                            std::mem::swap(left, right);
                            true
                        } else {
                            false
                        }
                    }
                    (false, true) => {
                        if let (Some(left), Some(right)) =
                            (first.find_splint_mut(b), second.find_splint_mut(a))
                        {
                            std::mem::swap(left, right);
                            true
                        } else {
                            false
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn rotate(&mut self, direction: RotateDirection) {
        fn collect_leaves_mut<'a>(node: &'a mut LayoutNode, leaves: &mut Vec<&'a mut Splint>) {
            match node {
                LayoutNode::Leaf(splint) => leaves.push(splint),
                LayoutNode::Branch { first, second, .. } => {
                    collect_leaves_mut(first, leaves);
                    collect_leaves_mut(second, leaves);
                }
            }
        }

        let mut leaves = Vec::new();
        collect_leaves_mut(self, &mut leaves);
        if leaves.len() < 2 {
            return;
        }
        match direction {
            RotateDirection::Forward => {
                for index in (1..leaves.len()).rev() {
                    let (left, right) = leaves.split_at_mut(index);
                    std::mem::swap(left[index - 1], right[0]);
                }
            }
            RotateDirection::Backward => {
                for index in 0..leaves.len() - 1 {
                    let (left, right) = leaves.split_at_mut(index + 1);
                    std::mem::swap(left[index], right[0]);
                }
            }
        }
    }

    fn path_to_target(node: &Self, target: SplintId, path: &mut Vec<bool>) -> bool {
        match node {
            Self::Leaf(splint) => splint.id == target,
            Self::Branch { first, second, .. } => {
                path.push(false);
                if Self::path_to_target(first, target, path) {
                    return true;
                }
                path.pop();
                path.push(true);
                if Self::path_to_target(second, target, path) {
                    return true;
                }
                path.pop();
                false
            }
        }
    }

    fn ancestor_branch_mut(&mut self, target: SplintId, ancestor: u16) -> Option<&mut Self> {
        let mut path = Vec::new();
        if !Self::path_to_target(self, target, &mut path) || usize::from(ancestor) >= path.len() {
            return None;
        }
        let branch_depth = path.len() - 1 - usize::from(ancestor);
        let mut node = self;
        for second in path.into_iter().take(branch_depth) {
            let Self::Branch {
                first,
                second: second_node,
                ..
            } = node
            else {
                return None;
            };
            node = if second { second_node } else { first };
        }
        matches!(node, Self::Branch { .. }).then_some(node)
    }

    pub(crate) fn set_ancestor_ratio(
        &mut self,
        target: SplintId,
        ancestor: u16,
        ratio: SplitRatio,
    ) -> bool {
        let Some(Self::Branch { ratio: current, .. }) = self.ancestor_branch_mut(target, ancestor)
        else {
            return false;
        };
        *current = ratio;
        true
    }

    pub(crate) fn transpose_parent(&mut self, target: SplintId) -> bool {
        let Some(Self::Branch { axis, .. }) = self.ancestor_branch_mut(target, 0) else {
            return false;
        };
        *axis = axis.transpose();
        true
    }

    /// Rebalances branch ratios proportionally by leaf count in thousandths,
    /// returning the leaf count of this subtree.
    pub(crate) fn equalize(&mut self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch {
                ratio,
                first,
                second,
                ..
            } => {
                let first_count = first.equalize();
                let second_count = second.equalize();
                let total = first_count.saturating_add(second_count);
                let first_scaled = u128::try_from(first_count).unwrap_or(u128::MAX);
                let total_scaled = u128::try_from(total).unwrap_or(u128::MAX).max(1);
                let proportional = first_scaled
                    .saturating_mul(1000)
                    .saturating_add(total_scaled / 2)
                    / total_scaled;
                let clamped =
                    proportional.clamp(u128::from(SplitRatio::MIN), u128::from(SplitRatio::MAX));
                if let Ok(value) = u16::try_from(clamped)
                    && let Ok(rebalanced) = SplitRatio::new(value)
                {
                    *ratio = rebalanced;
                }
                total
            }
        }
    }

    #[must_use]
    pub(crate) fn all_exited(&self) -> bool {
        match self {
            Self::Leaf(splint) => matches!(splint.state, SplintState::Exited(_)),
            Self::Branch { first, second, .. } => first.all_exited() && second.all_exited(),
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "a miss hands the subtree back by value; boxing it would allocate at every level"
    )]
    pub(crate) fn extract(self, target: SplintId) -> Result<(Splint, Option<Self>), Self> {
        match self {
            Self::Leaf(splint) if splint.id == target => Ok((splint, None)),
            leaf @ Self::Leaf(_) => Err(leaf),
            Self::Branch {
                axis,
                ratio,
                first,
                second,
            } => match first.extract(target) {
                Ok((extracted, None)) => Ok((extracted, Some(*second))),
                Ok((extracted, Some(first))) => Ok((
                    extracted,
                    Some(Self::Branch {
                        axis,
                        ratio,
                        first: Box::new(first),
                        second,
                    }),
                )),
                Err(first) => match second.extract(target) {
                    Ok((extracted, None)) => Ok((extracted, Some(first))),
                    Ok((extracted, Some(second))) => Ok((
                        extracted,
                        Some(Self::Branch {
                            axis,
                            ratio,
                            first: Box::new(first),
                            second: Box::new(second),
                        }),
                    )),
                    Err(second) => Err(Self::Branch {
                        axis,
                        ratio,
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                },
            },
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "a miss hands the subtree back by value; boxing it would allocate at every level"
    )]
    pub(crate) fn remove(self, target: SplintId) -> Result<Option<Self>, Self> {
        self.extract(target).map(|(_, remainder)| remainder)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_nested_splints() {
        let leaf = || LayoutNode::Leaf(Splint::shell(PathBuf::from("/tmp")));
        let layout = LayoutNode::Branch {
            axis: Axis::Horizontal,
            ratio: SplitRatio::new(500).unwrap(),
            first: Box::new(leaf()),
            second: Box::new(LayoutNode::Branch {
                axis: Axis::Vertical,
                ratio: SplitRatio::new(500).unwrap(),
                first: Box::new(leaf()),
                second: Box::new(leaf()),
            }),
        };

        assert_eq!(layout.splint_count(), 3);
    }

    #[test]
    fn ancestor_ratio_selects_the_requested_nested_branch() {
        let first = Splint::shell(PathBuf::from("/tmp"));
        let target = first.id;
        let mut layout = LayoutNode::Branch {
            axis: Axis::Horizontal,
            ratio: SplitRatio::new(500).unwrap(),
            first: Box::new(LayoutNode::Branch {
                axis: Axis::Vertical,
                ratio: SplitRatio::new(400).unwrap(),
                first: Box::new(LayoutNode::Leaf(first)),
                second: Box::new(LayoutNode::Leaf(Splint::shell(PathBuf::from("/tmp")))),
            }),
            second: Box::new(LayoutNode::Leaf(Splint::shell(PathBuf::from("/tmp")))),
        };

        assert!(layout.set_ancestor_ratio(target, 1, SplitRatio::new(700).unwrap()));
        let LayoutNode::Branch { ratio, first, .. } = layout else {
            panic!("expected outer branch");
        };
        assert_eq!(ratio.get(), 700);
        let LayoutNode::Branch { ratio, .. } = *first else {
            panic!("expected inner branch");
        };
        assert_eq!(ratio.get(), 400);
    }

    #[test]
    fn split_ratios_reject_empty_children() {
        assert_eq!(SplitRatio::new(0), Err(0));
        assert_eq!(SplitRatio::new(1).unwrap().get(), 1);
        assert_eq!(SplitRatio::new(999).unwrap().get(), 999);
        assert_eq!(SplitRatio::new(1000), Err(1000));
    }

    #[test]
    fn title_set_is_inferred_when_absent_and_written_only_when_needed() {
        let mut splint = Splint::shell(PathBuf::from("/tmp"));
        let mut value = serde_json::to_value(&splint).unwrap();
        // A default Splint serializes exactly as before the field existed.
        assert!(value.get("title_set").is_none());
        assert!(
            serde_json::from_value::<Splint>(value.clone())
                .unwrap()
                .uses_default_title()
        );

        // A Splint saved with a custom title before the field existed loads
        // as named.
        value["title"] = serde_json::json!("logs");
        let legacy: Splint = serde_json::from_value(value.clone()).unwrap();
        assert!(legacy.title_set);
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("title_set")
                .is_none()
        );

        // A custom title is always set, whatever the field says.
        value["title_set"] = serde_json::json!(false);
        assert!(serde_json::from_value::<Splint>(value).unwrap().title_set);

        // Only a Splint pinned to the default text needs the field.
        splint.title_set = true;
        let pinned = serde_json::to_value(&splint).unwrap();
        assert_eq!(pinned["title_set"], serde_json::json!(true));
        let decoded: Splint = serde_json::from_value(pinned).unwrap();
        assert_eq!(decoded, splint);
        assert!(!decoded.uses_default_title());
    }

    #[test]
    fn splint_ids_use_canonical_uuid_text() {
        let id = SplintId::new();
        assert_eq!(id.to_string().parse(), Ok(id));
        assert!("not-an-id".parse::<SplintId>().is_err());
    }

    #[test]
    fn floating_rect_validates_bounds_and_serde() {
        let full = FloatingRect::new(0, 0, 1000, 1000).unwrap();
        assert_eq!(
            (full.x(), full.y(), full.width(), full.height()),
            (0, 0, 1000, 1000)
        );
        let corner = FloatingRect::new(999, 999, 1, 1).unwrap();
        assert_eq!(
            (corner.x(), corner.y(), corner.width(), corner.height()),
            (999, 999, 1, 1)
        );
        let default = FloatingRect::default();
        assert_eq!(
            serde_json::from_value::<FloatingRect>(serde_json::to_value(default).unwrap()).unwrap(),
            default
        );

        assert_eq!(
            FloatingRect::new(0, 0, 0, 100),
            Err(FloatingRectError::ZeroDimension)
        );
        assert_eq!(
            FloatingRect::new(0, 0, 100, 0),
            Err(FloatingRectError::ZeroDimension)
        );
        assert_eq!(
            FloatingRect::new(1, 0, 1000, 100),
            Err(FloatingRectError::OutOfBounds)
        );
        assert_eq!(
            FloatingRect::new(0, 500, 100, 501),
            Err(FloatingRectError::OutOfBounds)
        );
        assert_eq!(
            FloatingRect::new(u16::MAX, 0, 1, 1),
            Err(FloatingRectError::OutOfBounds)
        );

        assert!(
            serde_json::from_value::<FloatingRect>(serde_json::json!({
                "x": 0, "y": 0, "width": 0, "height": 500
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<FloatingRect>(serde_json::json!({
                "x": 600, "y": 0, "width": 500, "height": 500
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<FloatingRect>(serde_json::json!({
                "x": 100, "y": 100, "width": 200, "height": 200, "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn layout_surgery_primitives_handle_swap_rotate_transpose_and_equalize() {
        assert_eq!(Axis::Horizontal.transpose(), Axis::Vertical);
        assert_eq!(Axis::Vertical.transpose(), Axis::Horizontal);

        let a = Splint::shell(PathBuf::from("/tmp"));
        let b = Splint::shell(PathBuf::from("/tmp"));
        let c = Splint::shell(PathBuf::from("/tmp"));
        let (a_id, b_id, c_id) = (a.id, b.id, c.id);

        let mut single = LayoutNode::Leaf(a.clone());
        assert_eq!(single.max_depth(), 1);
        assert_eq!(single.depth_of(a_id), Some(1));
        assert!(!single.transpose_parent(a_id));
        assert!(!single.swap_splints(a_id, a_id));
        single.rotate(RotateDirection::Forward);
        assert_eq!(single.equalize(), 1);

        let mut tree = LayoutNode::Branch {
            axis: Axis::Horizontal,
            ratio: SplitRatio::new(800).unwrap(),
            first: Box::new(LayoutNode::Leaf(a)),
            second: Box::new(LayoutNode::Branch {
                axis: Axis::Horizontal,
                ratio: SplitRatio::new(200).unwrap(),
                first: Box::new(LayoutNode::Leaf(b)),
                second: Box::new(LayoutNode::Leaf(c)),
            }),
        };
        assert_eq!(tree.max_depth(), 3);
        assert_eq!(tree.depth_of(a_id), Some(2));
        assert_eq!(tree.depth_of(c_id), Some(3));

        // Equalize weights outer branch 1:2 -> 333 and inner branch 1:1 -> 500.
        assert_eq!(tree.equalize(), 3);
        let LayoutNode::Branch {
            ratio: outer,
            second,
            ..
        } = &tree
        else {
            unreachable!()
        };
        assert_eq!(outer.get(), 333);
        let LayoutNode::Branch { ratio: inner, .. } = second.as_ref() else {
            unreachable!()
        };
        assert_eq!(inner.get(), 500);

        // Rotate forward: [A, B, C] -> [C, A, B], then backward -> [A, B, C].
        tree.rotate(RotateDirection::Forward);
        assert_eq!(leaf_ids(&tree), [c_id, a_id, b_id]);
        tree.rotate(RotateDirection::Backward);
        assert_eq!(leaf_ids(&tree), [a_id, b_id, c_id]);

        // Swap A and C across the root branch.
        assert!(tree.swap_splints(a_id, c_id));
        assert_eq!(leaf_ids(&tree), [c_id, b_id, a_id]);

        // Transpose immediate parent of A (now in inner branch).
        assert!(tree.transpose_parent(a_id));
        let LayoutNode::Branch {
            axis: outer_axis,
            second,
            ..
        } = &tree
        else {
            unreachable!()
        };
        assert_eq!(*outer_axis, Axis::Horizontal);
        let LayoutNode::Branch {
            axis: inner_axis, ..
        } = second.as_ref()
        else {
            unreachable!()
        };
        assert_eq!(*inner_axis, Axis::Vertical);
    }

    fn leaf_ids(node: &LayoutNode) -> Vec<SplintId> {
        match node {
            LayoutNode::Leaf(splint) => vec![splint.id],
            LayoutNode::Branch { first, second, .. } => {
                let mut ids = leaf_ids(first);
                ids.extend(leaf_ids(second));
                ids
            }
        }
    }
}
