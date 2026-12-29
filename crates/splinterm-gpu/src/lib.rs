//! Optional GPU rendering backend for Splinterm.
//!
//! Isolates `wgpu` and the audited Wayland surface creation boundary so the
//! `splinterm` library crate keeps `#![forbid(unsafe_code)]`.
