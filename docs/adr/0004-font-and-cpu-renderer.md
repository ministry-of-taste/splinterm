# ADR 0004: Use narrow fontconfig discovery with Swash and CPU SHM rendering

- **Status:** Accepted — renderer decisions remain current; external release authority superseded by [ADR 0013](0013-splinterm-owned-renderer-acceptance.md); amended for `0.4.0` with bit-exact CPU SHM fast paths and the optional audited `splinterm-gpu` backend
- **Date:** 2026-07-18
- **Amended:** 2026-09-04, 2026-12-28 (`0.4.0`)

## Context

The graphical client needs deterministic terminal cell metrics, shaping,
fallback, color emoji, custom box drawing, glyph caching, damage composition,
and scale-specific rasterization without adding unsafe first-party code.

A full `fontdb` system scan selected a different generic monospace face than the
active fontconfig configuration and took roughly three seconds in a debug
build. Narrow fontconfig resolution selected the configured JetBrains Mono Nerd
Font and explicit Noto CJK/emoji fallbacks in about 50–90 ms including file
reads, shaping, and cold raster setup. Swash parsed, shaped, and rasterized the
required corpus safely.

The initial pinned Foot/fcft comparisons covered representative ASCII, box
drawing, a Nerd Font glyph, a combining sequence, CJK, and color emoji. They
established placement, image dimensions, and ink bounds, but did not compare
all grayscale alpha bytes. Phase 8.1 corrected that evidence gap: the complete
printable-ASCII comparison found only 8 of 95 Swash masks byte-identical after
cell-height correction. The earlier representative evidence therefore cannot
support an exact-raster-parity claim. Foot's custom box geometry remains a safe
translation for the supported initial subset.

## Decision

Use a client-owned CPU renderer backed by:

- narrow fontconfig-compatible face resolution before Wayland dispatch;
- owned selected font bytes and face indices;
- Swash 0.2 for shaping and the current provisional outline/bitmap raster path;
  production grayscale rasterization remains subject to the Phase 8.1 decision
  below;
- explicit primary, CJK, and emoji ordering followed by Fontconfig's ordered
  outline fallback set;
- fixed terminal cell spans independent of fractional glyph advances;
- scale-specific glyph-image caches;
- Foot-derived custom geometry for supported box-drawing characters; and
- direct blending into premultiplied ARGB8888 SHM buffers, opaque by default
  with Foot-compatible default-background alpha when configured.

The current discovery adapter invokes `fc-match` for explicit patterns and once
for the ordered fallback set. It validates resolved family/style and records
Fontconfig charset coverage before opening only candidate files whose metadata
covers a rendered cell. Fontconfig's face index retains FreeType's packed
identity: the low 16 bits select a collection face and bits 16–30 select a
one-based named variable instance. FreeType receives that complete identity;
Swash receives the collection face plus the named instance's normalized
variation coordinates for metrics, shaping, and outline rasterization. Primary,
CJK, and emoji mappings remain immutable; dynamic fallback mappings use an
evictable 24-entry cache. Fontconfig discovery must not run repeatedly on the
Wayland dispatch path. Production configuration supplies the requested primary
pattern; generic `fontdb` monospace selection is not authoritative.

Regular, Bold, Italic, and Bold Italic faces must resolve to distinct identities
and preserve the terminal advance contract. Combining sequences are shaped as
clusters. CJK and emoji receive explicit two-cell spans. Color-emoji raster ink
may differ from fcft by one transparent-edge pixel; grayscale evidence requires
exact bounds for the pinned reference fonts.

Custom box drawing is a narrow safe-Rust translation of Foot 1.27.0
`box-drawing.c` at commit
`3c5b584b0eafa772eb4376fb6eaf6643399e190e`. Provenance and supported
codepoints remain documented in the module and `THIRD_PARTY.md`.

## Phase 8.1 amendment

The pinned reference host resolves 22 px JetBrains Mono through fontconfig with
antialiasing, slight hinting, no forced autohint, and embedded bitmaps enabled.
fcft consequently loads with FreeType's light hinting target and renders through
`FT_RENDER_MODE_NORMAL`. Swash 0.2.10 instead uses Skrifa's fixed smooth
horizontal-LCD hinting configuration and Zeno's alpha scan converter. Its public
API does not expose a FreeType-light-equivalent hinting target. Equal font,
size, advance, bounds, and output format therefore do not establish equal
pixels across these engines.

The default cell geometry now rounds the complete scaled line extent once,
matching Foot's 13×29 cell and 23 px baseline at the pinned 22 px fixture. This
improved the strict result from 0/95 to 8/95 passing characters. The remaining
87 alpha mismatches must not be hidden with glyph-specific offsets, alpha
patches, best-fit translation, or a broad image-similarity tolerance.

Regular, bold, italic, and bold-italic primary faces are now selected from cell
attributes and receive distinct cache identities. Synthetic style parity and
fallback style policy remain separate gates.

The selected production candidate is the dedicated `splinterm-freetype` crate
using system FreeType through the safe `freetype-rs` wrapper. It loads the
selected file/index at 72 DPI with FreeType's light hinting target, renders
normal grayscale, normalizes pitch into bounded owned alpha data, and exposes
no native pointers. No first-party unsafe code is required. Its initial pinned
U+0020–U+007E differential passes 95/95 with exact geometry and alpha bytes.

The bridge now backs the production scale/face-keyed snapshot cache for
non-color faces; the real production-cache exporter passes the pinned 95/95
ASCII gate. Swash remains responsible for shaping. Color emoji uses the
FreeType fixed strike selected by fcft and Foot's pixman Lanczos3 scaling path.

## Phase 8.1 closure decision

The accepted observable tolerance is zero for every closure lane: final ARGB
bytes, grayscale masks, cell metrics, advances, placement, four-sided ink and
padding geometry, decoration vectors, cursor composition, renderer-path output,
and accepted source-first scale cases. Comparators may not translate images,
widen tolerances, or regenerate references during CI. The pinned historical
reference is Foot 1.27.0 commit
`3c5b584b0eafa772eb4376fb6eaf6643399e190e`.

Strict Foot reference generation remains available when output-relevant
provenance matches the recorded Linux x86_64 font files/indices and hashes,
fontconfig/FreeType/fcft/pixman versions and policy, Foot patch/build options,
palette, geometry, scales, and explicit environment recorded by schema-v4
`tools/foot-oracle/provenance.json`. Cargo-lock, compiler-version, and complete
ambient Fontconfig-inventory identity are not comparison inputs. Under
[ADR 0013](0013-splinterm-owned-renderer-acceptance.md), Foot is an optional
historical differential rather than release authority; drift fails that
optional run instead of rewriting evidence or blocking a release.

The production cache policy is output-independent and bounded: 2,048 persistent
glyph entries, 64 MiB of glyph data, 24 raster faces, and a 4,096-entry active
frame warm-cache target that may retain only currently referenced overflow.
The client history window is separately bounded to 4,096 rows and 16 MiB.
Scale, face identity, raster size, theme, and output-DPI changes use explicit
cache keys or invalidation; cold/warm and full/damage/scroll-copy paths must
produce identical pixels.

Renderer ownership is explicit. `RendererResources` holds immutable
process-wide sizing, padding, and renderer options. Every graphical Window owns
one mutable `RenderContext` containing its output DPI, font zoom, background
alpha, and an `Arc` to one immutable `FontGeneration`. A generation owns the
complete resolved regular/bold/italic/bold-italic and ordered fallback metadata,
source fingerprints, and bounded sealed byte snapshots for the primary, CJK,
and emoji faces used by both Swash and the safe FreeType wrapper. Dynamic
fallback mappings remain lazy and bounded to 24 entries; their cache identity
includes the resolved source identity so a same-path font replacement cannot
reuse bytes from an older generation. Prepared frames retain their generation
and capture their context-dependent metrics and alpha, so composition and
deterministic capture do not consult ambient mutable state. Glyph and
raster-face cache keys include the generation identity; incremental refresh
rejects a generation mismatch.
Existing public configuration and capture signatures retain a separate
compatibility context, but production Wayland rendering uses explicit context
paths. Bounded native FreeType handles remain renderer-thread-local and are
cleared at successful generation publication; old bytes remain alive only while
an old prepared frame still retains its generation.

When `main.font` is unset, the client treats fontconfig `monospace` as native
Omarchy family authority and probes complete effective source identities every
ten seconds after an initial ten-second delay. This bounds idle Fontconfig
subprocess churn while retaining live following. Resolution, immutable
snapshotting, parsing, metric checks, and stable double-resolution run off Tokio
and Wayland dispatch paths. A valid candidate is fully prepared for active,
inactive, and hidden panes before one callback-boundary publication. Failure
leaves the active generation in place. Explicit `main.font` disables this
watcher. The startup-only documented JetBrains fallback is not available during
live updates.

Release budgets are enforced by `tools/performance/phase9-thresholds.json`.
Notable limits are 10/300 ms full-paint p95 at 80×24/240×80, 1/10 ms one-row
paint p95, 128/256 MiB renderer RSS, 256 MiB graphical RSS, 128 MiB SHM, five
idle CPU ticks over two seconds, 100 ms post-output input response, two seconds
for twelve resizes, and three seconds for reattach. Reference-host measurements
are maintainer records rather than public product documentation.

Intentional or deferred Foot divergences are:

- Swash shapes text while safe FreeType/fcft-compatible paths rasterize
  grayscale and color glyphs; engine identity may differ but accepted output
  lanes do not.
- Splinterm translates the supported Foot box-drawing geometry into safe Rust.
- Configuration is a documented subset. Background `alpha` supports Foot's
  default mode, and opt-in native blur uses compositor-owned
  `ext-background-effect-v1` presentation state when translucent and supported.
  This remains a staging protocol, initially validated against Hyprland 0.56.1
  or newer. Missing protocol capability falls back to ordinary transparency;
  `alpha-mode=matching/all` remains unsupported.
- `TERM=xterm-256color` is advertised until a tested project terminfo and full
  Foot keyboard contract exist; claiming `TERM=foot` broke Neovim input.
- The extra exploratory `underline-double-indexed` 1.25× case is recorded as
  non-exact outside the reviewed closure set; no tolerance/reference changed.
- Sixels, synthetic styled fallback, advanced URL/configuration behavior, and
  other declared MVP non-goals remain deferred.

The accepted implementation additionally covers real Hyprland/Omarchy lifecycle
behavior, Fcitx5/Mozc preedit/commit, clipboard paths, live theme integration,
focus-safe history, and application-keypad text input.

## Consequences

- The renderer remains disposable derived state in the graphical client.
- Native blur is also disposable graphical-client presentation state. It does
  not change CPU-rendered SHM pixels, terminal snapshots, or renderer oracle
  semantics; blur algorithm and cost remain compositor policy.
- The daemon, protocol, and terminal-semantic crates gain no font or graphics
  dependencies.
- CPU SHM rendering remains the baseline; a future GPU renderer must preserve
  the same cell, fallback, shaping, and damage semantics.
- Glyph caches are invalidated and rerasterized when physical scale or font
  identity changes; generation-keyed entries cannot cross a live family swap.
- A live family swap preserves Window size, configured font size and policy,
  padding, output DPI, runtime zoom, modal and IME state, topology, focus, and
  history. Existing controller authority may emit one final changed PTY size;
  observers do not acquire control for font reconciliation.
- Full-window blend is fast for the current evidence row, but terminal rendering
  must consume semantic damage rather than repaint large windows continuously.
- Fontconfig process startup is acceptable for the first client slice but may be
  replaced by a cached or dedicated safe adapter without changing renderer
  contracts.
- The accepted mechanism does not imply terminal usability; snapshot, cursor,
  selection, and input rendering remain separate work.

## Validation

Maintainer-private validation records cover font discovery, initial visual,
direct fcft-mask, style, ink-bound, release timing, and strict 95-character
grayscale-mask parity. Public Splinterm-owned unit, integration, and adopted
fixture tests enforce deterministic blending, clipping, shaped placement,
mask/color ink bounds, Foot-derived box geometry, cache reuse, and capture
encoding. Retained Foot comparisons are advisory historical differentials under
ADR 0013.

## Amendment (0.4.0): bit-exact CPU SHM fast paths and optional audited `splinterm-gpu`

Splinterm `0.4.0` adds rendering headroom on two complementary paths without
weakening the deterministic CPU SHM oracle or the `#![forbid(unsafe_code)]`
policy of the `splinterm` client crate:

1. **Bit-exact CPU SHM fast paths (`crates/splinterm/src/renderer/`):**
   `raster.rs`, `compose.rs`, and `frame.rs` accelerate safe CPU composition
   with pre-clipped scanline glyph blending, alpha `0`/`255` fast paths,
   horizontal background run coalescing, and an indexed glyph lookup table that
   avoids per-glyph `HashMap` lookups during composition. Output remains
   byte-for-byte identical to the ADR 0004 / ADR 0013 CPU SHM contract.
2. **Optional audited GPU backend (`crates/splinterm-gpu`):**
   - **Single-site `unsafe` isolation:** `crates/splinterm` retains
     `#![forbid(unsafe_code)]` (enforced by
     `crates/splinterd/tests/unsafe_boundary_audit.rs`). `wgpu` (Vulkan/GLES,
     WGSL) lives exclusively in the leaf crate `crates/splinterm-gpu` under
     `[lints.rust] unsafe_code = "deny"` with a single audited
     `#[allow(unsafe_code)]` site wrapping `wgpu::Instance::create_surface_unsafe`
     via `raw-window-handle 0.6` over `wayland-client`'s `Connection::display_ptr()`
     and `WlSurface::id().as_ptr()`. `GpuSurface` holds a strong SCTK
     `Window` owner and the display `Connection` obtained from its surface.
     It drops `wgpu::Surface` before either owner. A proxy clone alone cannot
     delay the toolkit's explicit surface destruction.
   - **Feature-gated and client-only:** `crates/splinterm` gates the backend
     behind Cargo feature `gpu = ["dep:splinterm-gpu"]` (enabled by default;
     `--no-default-features` and the Nix `splinterm-no-gpu` output build a pure
     CPU SHM client with no `wgpu` dependency). `splinterd`, `splinterm-relay`,
     and `splinterm-mcp` never depend on `splinterm-gpu` or `wgpu`.
   - **Hardware-only with automatic CPU SHM fallback:** `[renderer] backend`
     accepts `auto` (default), `cpu`, or `gpu`, overridable with
     `SPLINTERM_RENDERER`. Adapter selection probes hardware Vulkan/GLES
     adapters, explicitly rejects software rasterizers (`DeviceType::Cpu`,
     `llvmpipe`, `lavapipe`), enforces device `max_texture_dimension_2d` bounds
     before texture allocation, and falls back cleanly to CPU SHM on startup
     failure or unrecoverable `SurfaceError::Lost` / `OutOfMemory` mid-session
     without dropping the Window or any live Splints. Short-lived trusted
     consent and picker dialogs remain on CPU SHM to avoid GPU startup cost.
     Frames with a history strip, control or display notice, or upgrade banner
     also use CPU SHM so their paint and hit regions stay together. Returning
     to SHM after a GPU frame forces a full repaint.
   - Glyph identity includes effective pixel size. Texture identity includes
     dimensions and pixel format. An atlas reset starts a clean pass. Further
     retries require growth within the texture budgets. Missing draw resources
     abort submission and select CPU SHM.
   - **Zero-divergence hybrid composition:** Both backends consume the same
     `SnapshotFrame` (Swash shaping, FreeType/fcft grayscale masks, Pixman
     color emoji, Foot-derived box drawing, premultiplied BGRA `ImageContent`,
     `WindowGeometry`, and `PaneLayout`). On the GPU path, instanced WGSL
     passes draw premultiplied backgrounds (preserving transparency and
     compositor `ext-background-effect-v1` blur), bounded LRU `Rgba8Unorm`
     terminal image textures, bounded shelf-packed `R8Unorm` monochrome and
     `Rgba8Unorm` color-emoji atlases, and decorations/cursor/selection/dividers
     with hardware scissor clipping. Window chrome and overlays (tab strip,
     status bar, Explorer, command palette, search bar, Quick-Select hints, and
     banners) continue using the deterministic CPU painters uploaded as
     dirty-tracked premultiplied BGRA8 textures only when chrome changes.
   - **Oracle authority unchanged:** CPU SHM remains the zero-tolerance
     deterministic release oracle under
     [ADR 0013](0013-splinterm-owned-renderer-acceptance.md); `splinterm-gpu`
     adds bounded atlas, eviction, dimension-bound, and software-adapter
     rejection unit tests alongside offscreen parity checks where hardware GPU
     support exists.
