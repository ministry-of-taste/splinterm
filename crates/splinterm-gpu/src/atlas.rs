//! Bounded shelf-packed texture atlas allocator for monochrome (`R8Unorm`) and
//! color (`Rgba8Unorm`) glyphs.
//!
//! This module is pure CPU logic with zero GPU dependencies so packing, growth,
//! hard memory caps, and clean eviction resets are thoroughly testable without
//! a GPU device.

use std::{collections::HashMap, hash::Hash};

use thiserror::Error;

/// Default maximum byte budget for the monochrome `R8Unorm` glyph atlas (16 MiB = 4096x4096x1).
pub const DEFAULT_MONO_ATLAS_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum byte budget for the color `Rgba8Unorm` emoji/glyph atlas (16 MiB = 2048x2048x4).
pub const DEFAULT_COLOR_ATLAS_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Configuration bounds for a [`ShelfAtlas`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasConfig {
    /// Initial texture width in pixels.
    pub initial_width: u32,
    /// Initial texture height in pixels.
    pub initial_height: u32,
    /// Hard maximum texture width in pixels.
    pub max_width: u32,
    /// Hard maximum texture height in pixels.
    pub max_height: u32,
    /// Inter-entry texel padding to prevent filter bleed across neighbors.
    pub padding: u32,
    /// Bytes per pixel (`1` for `R8Unorm`, `4` for `Rgba8Unorm`).
    pub bytes_per_pixel: usize,
    /// Hard maximum GPU backing store size in bytes.
    pub max_bytes: usize,
}

impl AtlasConfig {
    /// Default bounded configuration for monochrome `R8Unorm` glyphs.
    #[must_use]
    pub const fn mono_r8_default() -> Self {
        Self {
            initial_width: 1024,
            initial_height: 1024,
            max_width: 4096,
            max_height: 4096,
            padding: 1,
            bytes_per_pixel: 1,
            max_bytes: DEFAULT_MONO_ATLAS_MAX_BYTES,
        }
    }

    /// Default bounded configuration for color `Rgba8Unorm` emoji/glyphs.
    #[must_use]
    pub const fn color_rgba8_default() -> Self {
        Self {
            initial_width: 512,
            initial_height: 512,
            max_width: 2048,
            max_height: 2048,
            padding: 1,
            bytes_per_pixel: 4,
            max_bytes: DEFAULT_COLOR_ATLAS_MAX_BYTES,
        }
    }

    /// Validates configuration invariants.
    ///
    /// # Errors
    /// Returns [`AtlasError::InvalidConfig`] if dimensions, pixel size, or
    /// memory caps are inconsistent.
    pub fn validate(&self) -> Result<(), AtlasError> {
        if self.initial_width == 0 || self.initial_height == 0 {
            return Err(AtlasError::InvalidConfig(
                "initial atlas dimensions must be non-zero",
            ));
        }
        if self.max_width < self.initial_width || self.max_height < self.initial_height {
            return Err(AtlasError::InvalidConfig(
                "max atlas dimensions must be >= initial dimensions",
            ));
        }
        if self.bytes_per_pixel == 0 {
            return Err(AtlasError::InvalidConfig(
                "bytes_per_pixel must be non-zero",
            ));
        }
        let initial_bytes = checked_tex_bytes(
            self.initial_width,
            self.initial_height,
            self.bytes_per_pixel,
        )
        .ok_or(AtlasError::InvalidConfig(
            "initial atlas byte size overflows usize",
        ))?;
        if initial_bytes > self.max_bytes {
            return Err(AtlasError::InvalidConfig(
                "initial atlas byte size exceeds max_bytes cap",
            ));
        }
        Ok(())
    }
}

/// Errors produced by [`ShelfAtlas`].
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum AtlasError {
    /// Atlas configuration parameters were invalid.
    #[error("invalid atlas configuration: {0}")]
    InvalidConfig(&'static str),

    /// Attempted to allocate a zero-width or zero-height glyph.
    #[error("atlas entry dimensions must be non-zero")]
    ZeroSizedEntry,

    /// Entry exceeds the atlas's hard maximum dimensions or byte cap.
    #[error(
        "atlas entry {width}x{height} exceeds hard atlas limit {max_width}x{max_height} ({max_bytes} bytes)"
    )]
    EntryTooLarge {
        /// Requested entry width.
        width: u32,
        /// Requested entry height.
        height: u32,
        /// Configured hard maximum width.
        max_width: u32,
        /// Configured hard maximum height.
        max_height: u32,
        /// Configured hard maximum bytes.
        max_bytes: usize,
    },
}

/// Allocated sub-rectangle inside a [`ShelfAtlas`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasAllocation {
    /// Left texel offset in the atlas texture.
    pub x: u32,
    /// Top texel offset in the atlas texture.
    pub y: u32,
    /// Allocated width in texels.
    pub width: u32,
    /// Allocated height in texels.
    pub height: u32,
}

impl AtlasAllocation {
    /// Computes normalized UV bounds `[u0, v0, u1, v1]` for an atlas of size
    /// `(atlas_width, atlas_height)`.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "atlas dimensions are capped at <= 4096 texels, well within exact f32 range"
    )]
    pub fn uv_rect(self, atlas_width: u32, atlas_height: u32) -> [f32; 4] {
        let inv_w = 1.0 / (atlas_width.max(1) as f32);
        let inv_h = 1.0 / (atlas_height.max(1) as f32);
        [
            self.x as f32 * inv_w,
            self.y as f32 * inv_h,
            self.x.saturating_add(self.width) as f32 * inv_w,
            self.y.saturating_add(self.height) as f32 * inv_h,
        ]
    }
}

/// Result of looking up or inserting a key into a [`ShelfAtlas`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtlasInsertOutcome {
    /// Entry was already cached in the atlas.
    Hit(AtlasAllocation),
    /// Entry was newly placed in the atlas.
    Inserted {
        /// Allocated texel rectangle to upload into.
        allocation: AtlasAllocation,
        /// `true` if the atlas grew to new dimensions (caller must reallocate GPU texture).
        resized: bool,
        /// `true` if existing entries were cleanly evicted/reset before placing this entry.
        evicted_all: bool,
    },
}

#[derive(Clone, Copy, Debug)]
struct Shelf {
    y: u32,
    height: u32,
    next_x: u32,
}

/// Deterministic, bounded shelf-packing atlas allocator keyed by `K`.
#[derive(Debug)]
pub struct ShelfAtlas<K> {
    config: AtlasConfig,
    width: u32,
    height: u32,
    next_y: u32,
    shelves: Vec<Shelf>,
    entries: HashMap<K, AtlasAllocation>,
    epoch: u64,
    reset_count: u64,
}

impl<K: Eq + Hash + Clone> ShelfAtlas<K> {
    /// Creates a new empty shelf-packed atlas with `config`.
    ///
    /// # Errors
    /// Returns [`AtlasError::InvalidConfig`] if `config` violates bounds.
    pub fn new(config: AtlasConfig) -> Result<Self, AtlasError> {
        config.validate()?;
        Ok(Self {
            width: config.initial_width,
            height: config.initial_height,
            config,
            next_y: 0,
            shelves: Vec::new(),
            entries: HashMap::new(),
            epoch: 0,
            reset_count: 0,
        })
    }

    /// Current atlas texture width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Current atlas texture height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Backing GPU texture size in bytes for the current atlas dimensions.
    #[must_use]
    pub fn backing_bytes(&self) -> usize {
        checked_tex_bytes(self.width, self.height, self.config.bytes_per_pixel)
            .unwrap_or(self.config.max_bytes)
    }

    /// Configured hard byte cap.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.config.max_bytes
    }

    /// Number of currently cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entries are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Monotonic epoch incremented on every atlas growth or eviction reset.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Number of times the atlas performed an eviction reset or growth reset.
    #[must_use]
    pub const fn reset_count(&self) -> u64 {
        self.reset_count
    }

    /// Looks up an existing allocation by key.
    #[must_use]
    pub fn get(&self, key: &K) -> Option<AtlasAllocation> {
        self.entries.get(key).copied()
    }

    /// Computes normalized UV bounds for a cached key, if present.
    #[must_use]
    pub fn uv_rect(&self, key: &K) -> Option<[f32; 4]> {
        self.get(key)
            .map(|alloc| alloc.uv_rect(self.width, self.height))
    }

    /// Clears all packed entries and shelves without changing current dimensions,
    /// bumping [`Self::epoch`].
    pub fn reset(&mut self) {
        self.entries.clear();
        self.shelves.clear();
        self.next_y = 0;
        self.epoch = self.epoch.saturating_add(1);
        self.reset_count = self.reset_count.saturating_add(1);
    }

    /// Returns an existing allocation for `key`, or allocates a new slot of
    /// `width x height` texels.
    ///
    /// When the current shelves are full:
    /// 1. The atlas grows (within `max_width`, `max_height`, and `max_bytes`),
    ///    cleanly resetting previous entries so the caller reallocates the GPU
    ///    texture.
    /// 2. Once at the hard cap, the atlas performs a clean eviction reset and
    ///    places the entry at the origin.
    ///
    /// # Errors
    /// Returns [`AtlasError::ZeroSizedEntry`] for zero dimensions or
    /// [`AtlasError::EntryTooLarge`] if the entry cannot fit even at the hard cap.
    pub fn insert_or_get(
        &mut self,
        key: K,
        entry_width: u32,
        entry_height: u32,
    ) -> Result<AtlasInsertOutcome, AtlasError> {
        if entry_width == 0 || entry_height == 0 {
            return Err(AtlasError::ZeroSizedEntry);
        }
        if let Some(existing) = self.entries.get(&key).copied() {
            return Ok(AtlasInsertOutcome::Hit(existing));
        }

        let entry_bytes = checked_tex_bytes(entry_width, entry_height, self.config.bytes_per_pixel);
        if entry_width > self.config.max_width
            || entry_height > self.config.max_height
            || entry_bytes.is_none_or(|bytes| bytes > self.config.max_bytes)
        {
            return Err(AtlasError::EntryTooLarge {
                width: entry_width,
                height: entry_height,
                max_width: self.config.max_width,
                max_height: self.config.max_height,
                max_bytes: self.config.max_bytes,
            });
        }

        if let Some(allocation) = self.try_pack(entry_width, entry_height) {
            self.entries.insert(key, allocation);
            return Ok(AtlasInsertOutcome::Inserted {
                allocation,
                resized: false,
                evicted_all: false,
            });
        }

        // Try growing the atlas within hard dimension and memory caps.
        let mut resized = false;
        while self.try_grow_step() {
            resized = true;
            if entry_width <= self.width && entry_height <= self.height {
                break;
            }
        }

        if resized {
            self.reset();
            if let Some(allocation) = self.try_pack(entry_width, entry_height) {
                self.entries.insert(key, allocation);
                return Ok(AtlasInsertOutcome::Inserted {
                    allocation,
                    resized: true,
                    evicted_all: true,
                });
            }
            return Err(AtlasError::EntryTooLarge {
                width: entry_width,
                height: entry_height,
                max_width: self.config.max_width,
                max_height: self.config.max_height,
                max_bytes: self.config.max_bytes,
            });
        }

        // Already at hard cap: perform a clean full eviction reset and place fresh.
        self.reset();
        let allocation =
            self.try_pack(entry_width, entry_height)
                .ok_or(AtlasError::EntryTooLarge {
                    width: entry_width,
                    height: entry_height,
                    max_width: self.config.max_width,
                    max_height: self.config.max_height,
                    max_bytes: self.config.max_bytes,
                })?;
        self.entries.insert(key, allocation);
        Ok(AtlasInsertOutcome::Inserted {
            allocation,
            resized: false,
            evicted_all: true,
        })
    }

    fn try_pack(&mut self, entry_width: u32, entry_height: u32) -> Option<AtlasAllocation> {
        if entry_width > self.width || entry_height > self.height {
            return None;
        }

        // Best-fit existing shelf whose height matches entry_height within 2x.
        let mut best_index: Option<usize> = None;
        let mut best_waste = u32::MAX;
        for (index, shelf) in self.shelves.iter().enumerate() {
            if shelf.height < entry_height {
                continue;
            }
            if shelf.height > entry_height.saturating_mul(2) {
                continue;
            }
            let fits_x = shelf
                .next_x
                .checked_add(entry_width)
                .is_some_and(|end| end <= self.width);
            if !fits_x {
                continue;
            }
            let waste = shelf.height - entry_height;
            if waste < best_waste {
                best_waste = waste;
                best_index = Some(index);
            }
        }

        if let Some(index) = best_index {
            let target_shelf = &mut self.shelves[index];
            let allocation = AtlasAllocation {
                x: target_shelf.next_x,
                y: target_shelf.y,
                width: entry_width,
                height: entry_height,
            };
            target_shelf.next_x = target_shelf
                .next_x
                .saturating_add(entry_width)
                .saturating_add(self.config.padding);
            return Some(allocation);
        }

        // Open a new shelf if vertical space remains.
        let end_y = self.next_y.checked_add(entry_height)?;
        if end_y > self.height {
            return None;
        }
        let y = self.next_y;
        self.next_y = end_y.saturating_add(self.config.padding);
        let next_x = entry_width.saturating_add(self.config.padding);
        self.shelves.push(Shelf {
            y,
            height: entry_height,
            next_x,
        });
        Some(AtlasAllocation {
            x: 0,
            y,
            width: entry_width,
            height: entry_height,
        })
    }

    fn try_grow_step(&mut self) -> bool {
        let candidate_w = self.width.saturating_mul(2).min(self.config.max_width);
        let candidate_h = self.height.saturating_mul(2).min(self.config.max_height);
        let can_grow_w = candidate_w > self.width
            && checked_tex_bytes(candidate_w, self.height, self.config.bytes_per_pixel)
                .is_some_and(|bytes| bytes <= self.config.max_bytes);
        let can_grow_h = candidate_h > self.height
            && checked_tex_bytes(self.width, candidate_h, self.config.bytes_per_pixel)
                .is_some_and(|bytes| bytes <= self.config.max_bytes);

        match (can_grow_w, can_grow_h) {
            (true, true) => {
                if self.width <= self.height {
                    self.width = candidate_w;
                } else {
                    self.height = candidate_h;
                }
                true
            }
            (true, false) => {
                self.width = candidate_w;
                true
            }
            (false, true) => {
                self.height = candidate_h;
                true
            }
            (false, false) => false,
        }
    }
}

fn checked_tex_bytes(width: u32, height: u32, bytes_per_pixel: usize) -> Option<usize> {
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(bytes_per_pixel)
}
