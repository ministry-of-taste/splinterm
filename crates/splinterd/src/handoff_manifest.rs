//! Canonical body-free handoff and rollback manifest schema v1.
//!
//! This internal daemon-generation ABI names authority and anonymous descriptor
//! slots only. Terminal checkpoint schema v2 embeds completed image state in its
//! terminal body, so `image_state = not_present` means no separate image-body
//! descriptor. Other body-bearing state remains in separately sealed descriptors.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use splinterm_core::{DojoId, LairId, SplintId};
use thiserror::Error;

use crate::{
    executable_snapshot::{
        HandoffExecutableSnapshots, MAX_EXECUTABLE_SNAPSHOT_BYTES, PACKAGED_OWNER_UID,
        REQUIRED_EXECUTABLE_SEALS, SealedExecutablePair,
    },
    handoff_compatibility::{
        BuildIdentity, BuildVersion, CompatibilityError, ExecutablePairBinding,
        ExecutablePairPreflight, NegotiatedHandoff, RunningHandoffGeneration, negotiate_handoff,
    },
    handoff_descriptors::{HandoffDescriptorSlot, MAX_HANDOFF_DESCRIPTORS},
    handoff_preflight::SealedPreflightReports,
    install_prefix::{names_pair_in, validate_install_prefix_path},
    package_provenance::ValidatedHandoffPackageProvenance,
};

pub const HANDOFF_MANIFEST_SCHEMA_V1: u16 = 1;
pub const MAX_HANDOFF_MANIFEST_BYTES: usize = 256 * 1024;
// A manifest carries only registered live Splints, which with retiring ones
// never exceed the daemon-wide live limit.
pub const MAX_MANIFEST_SPLINTS: usize = crate::MAX_LIVE_SPLINTS;
// Every Lair and Dojo in a manifest holds a live Splint. Transient Lairs are not
// capped like persistent ones, so only the Splint bound limits either count.
pub const MAX_MANIFEST_LAIRS: usize = MAX_MANIFEST_SPLINTS;
pub const MAX_MANIFEST_DOJOS: usize = MAX_MANIFEST_SPLINTS;
// One record per trusted local Window a handoff names, each indexed by a u8.
pub const MAX_MANIFEST_WINDOWS: usize = splinterm_protocol::MAX_HANDOFF_WINDOWS;
const _: () = assert!(MAX_MANIFEST_WINDOWS <= u8::MAX as usize + 1);
// No two Windows share an old connection, and the daemon admits at most
// `CONNECTION_LIMIT` connections at once.
pub const MAX_MANIFEST_WINDOW_CONNECTIONS: usize = crate::CONNECTION_LIMIT;
const MAX_INHERITED_FD: u32 = i32::MAX as u32;
const UNIX_FILE_TYPE_MASK: u32 = 0o170_000;
const UNIX_REGULAR_FILE: u32 = 0o100_000;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestKind {
    Forward,
    Rollback,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HandoffId([u8; 16]);

impl HandoffId {
    /// Creates one nonzero operation identity.
    ///
    /// # Errors
    /// Rejects the reserved all-zero value.
    pub fn new(bytes: [u8; 16]) -> Result<Self, ManifestError> {
        if bytes == [0; 16] {
            return Err(ManifestError::InvalidIdentity);
        }
        Ok(Self(bytes))
    }

    #[must_use]
    pub const fn bytes(self) -> [u8; 16] {
        self.0
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffManifestV1 {
    pub schema: u16,
    pub kind: ManifestKind,
    pub handoff_id: HandoffId,
    pub source_generation: GenerationEvidence,
    pub target_generation: GenerationEvidence,
    /// The `Hello.daemon_generation` the source daemon serves.
    pub source_daemon_generation: u64,
    /// The `Hello.daemon_generation` the target serves once it adopts: one
    /// past the source for a forward manifest, and the old generation again
    /// for a rollback manifest.
    pub target_daemon_generation: u64,
    pub topology_revision: u64,
    pub durable_state_generation: u64,
    pub private_protocol: u16,
    pub handoff_protocol: u16,
    pub terminal_checkpoint_schema: u16,
    pub descriptor_manifest_schema: u16,
    /// The installed-prefix authority both generations share: the directory
    /// holding `splinterd`, `splinterm`, and their helpers. Every executable
    /// pair in the manifest was captured from `<install_prefix>/splinterd` and
    /// `<install_prefix>/splinterm`. A daemon adopted from a sealed memfd
    /// (M3.8/M3.10) takes its prefix from here, since its running image no
    /// longer has an installed path.
    pub install_prefix: PathBuf,
    pub executable_pairs: ExecutablePairSetEvidence,
    pub counterpart_manifest_slot: HandoffDescriptorSlot,
    pub splints: Vec<ManifestSplint>,
    /// Registered Splints the source excluded from capture because their
    /// process had already exited (amended into v1 before 0.2.0, Plan 0061
    /// D3). The target reaps each child by its recorded PID and records its
    /// real exit, and reclaims an empty Dojo slice no adopted scope counts.
    /// Omitted from the canonical encoding when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_splints: Vec<ManifestExcludedSplint>,
    /// Trusted local Windows whose continuation crosses the handoff (amended
    /// into v1 before 0.2.0, Plan 0061 D3). Each record owns the
    /// `ClientProcess(index)` and `Continuation(index)` descriptor slots.
    /// Omitted from the canonical encoding when empty, so a manifest without
    /// Windows encodes exactly as it did before the amendment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<ManifestWindow>,
    pub descriptors: Vec<ManifestDescriptor>,
}

impl HandoffManifestV1 {
    /// Validates decoded structure and rebinds all executable and version authority.
    ///
    /// # Errors
    /// Rejects structural invalidity, executable/report substitution, capability
    /// gaps, or any generation/version value other than the daemon-owned
    /// three-generation negotiation result.
    ///
    /// Manifest executable evidence is not package provenance. The opaque
    /// provenance argument proves that both package records were already
    /// validated against these exact sealed generations.
    pub fn validate_authority_against(
        &self,
        running: RunningHandoffGeneration,
        snapshots: &HandoffExecutableSnapshots,
        reports: &SealedPreflightReports,
        provenance: &ValidatedHandoffPackageProvenance,
    ) -> Result<(), ManifestError> {
        validate_manifest(self)?;
        // This manifest's generation came from exactly this installation.
        // In-place upgrades share one install prefix across both generations;
        // Nix store upgrades bind each manifest to its own store output's `bin/`.
        let expected_pair = match self.kind {
            ManifestKind::Forward => snapshots.forward(),
            ManifestKind::Rollback => snapshots.rollback(),
        };
        if !names_pair_in(&self.install_prefix, expected_pair) {
            return Err(ManifestError::InvalidInstallPrefix);
        }
        // The running daemon is the rollback build, whose package identity
        // binds its capability ranges. A narrower copied range would steer
        // negotiation below what that build advertises.
        if running.capabilities != reports.rollback.capabilities {
            return Err(ManifestError::CapabilityMismatch);
        }
        let negotiated = negotiate_handoff(running, reports.forward, reports.rollback, snapshots)
            .map_err(|error| match error {
            CompatibilityError::ForwardSnapshotMismatch
            | CompatibilityError::RollbackSnapshotMismatch => ManifestError::InvalidExecutables,
            CompatibilityError::InvalidRange
            | CompatibilityError::InvalidBuildIdentity
            | CompatibilityError::RollbackGenerationMismatch
            | CompatibilityError::Incompatible(_) => ManifestError::CapabilityMismatch,
        })?;
        validate_negotiated_contract(self, negotiated)?;
        provenance
            .validate_against(snapshots, reports.forward, reports.rollback)
            .map_err(|_| ManifestError::InvalidExecutables)?;
        self.executable_pairs.validate_against(snapshots, reports)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationEvidence {
    pub build_identity: [u8; 32],
    pub build_version: ManifestBuildVersion,
}

impl GenerationEvidence {
    #[must_use]
    pub const fn from_preflight(preflight: ExecutablePairPreflight) -> Self {
        Self {
            build_identity: preflight.pair_build_identity.as_bytes(),
            build_version: ManifestBuildVersion::from_build_version(preflight.pair_build_version),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestBuildVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl ManifestBuildVersion {
    #[must_use]
    pub const fn from_build_version(version: BuildVersion) -> Self {
        Self {
            major: version.major,
            minor: version.minor,
            patch: version.patch,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutablePairSetEvidence {
    pub forward: ManifestExecutablePair,
    pub rollback: ManifestExecutablePair,
}

impl ExecutablePairSetEvidence {
    /// Captures manifest evidence from the exact authenticated sealed pairs.
    ///
    /// # Errors
    /// Rejects either preflight report unless it binds the corresponding sealed
    /// daemon/client pair.
    pub fn from_verified(
        snapshots: &HandoffExecutableSnapshots,
        reports: &SealedPreflightReports,
    ) -> Result<Self, ManifestError> {
        Ok(Self {
            forward: ManifestExecutablePair::from_verified(snapshots.forward(), reports.forward)?,
            rollback: ManifestExecutablePair::from_verified(
                snapshots.rollback(),
                reports.rollback,
            )?,
        })
    }

    /// Rebinds decoded evidence to parent-owned snapshots and authenticated reports.
    ///
    /// Structural manifest validation alone cannot prove that decoded identities
    /// name the descriptors still owned by the coordinator. Call this before the
    /// evidence is accepted as live handoff authority.
    ///
    /// # Errors
    /// Rejects snapshot/report mismatch or any decoded evidence substitution.
    pub fn validate_against(
        &self,
        snapshots: &HandoffExecutableSnapshots,
        reports: &SealedPreflightReports,
    ) -> Result<(), ManifestError> {
        let expected = Self::from_verified(snapshots, reports)?;
        if *self != expected {
            return Err(ManifestError::InvalidExecutables);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestExecutablePair {
    pub daemon: ManifestExecutableImage,
    pub client: ManifestExecutableImage,
    pub generation: GenerationEvidence,
}

impl ManifestExecutablePair {
    /// Captures one pair only when preflight names its exact sealed descriptors.
    ///
    /// # Errors
    /// Rejects a preflight report bound to any other daemon/client snapshots.
    pub fn from_verified(
        pair: &SealedExecutablePair,
        preflight: ExecutablePairPreflight,
    ) -> Result<Self, ManifestError> {
        if preflight.snapshots != ExecutablePairBinding::from_snapshots(pair) {
            return Err(ManifestError::InvalidExecutables);
        }
        let generation = GenerationEvidence::from_preflight(preflight);
        validate_generation(generation).map_err(|_| ManifestError::InvalidExecutables)?;
        Ok(Self {
            daemon: ManifestExecutableImage::from_snapshot(pair.daemon()),
            client: ManifestExecutableImage::from_snapshot(pair.client()),
            generation,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestExecutableImage {
    pub source_device: u64,
    pub source_inode: u64,
    pub source_owner_uid: u32,
    pub source_mode: u32,
    pub source_size: u64,
    pub source_sha256: [u8; 32],
    pub snapshot_device: u64,
    pub snapshot_inode: u64,
    pub snapshot_size: u64,
    pub snapshot_sha256: [u8; 32],
    pub snapshot_seals: u32,
}

impl ManifestExecutableImage {
    fn from_snapshot(snapshot: &crate::executable_snapshot::SealedExecutableSnapshot) -> Self {
        let source = snapshot.source();
        let sealed = snapshot.snapshot();
        Self {
            source_device: source.device,
            source_inode: source.inode,
            source_owner_uid: source.owner_uid,
            source_mode: source.mode,
            source_size: source.size,
            source_sha256: source.sha256,
            snapshot_device: sealed.device,
            snapshot_inode: sealed.inode,
            snapshot_size: sealed.size,
            snapshot_sha256: sealed.sha256,
            snapshot_seals: sealed.seals.bits(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDescriptor {
    pub slot: HandoffDescriptorSlot,
    pub inherited_fd: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSplint {
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    /// Only present when a live layout move changed the owning Dojo.
    /// The original slice need no longer have a corresponding layout node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_dojo_id: Option<DojoId>,
    pub splint_id: SplintId,
    pub incarnation: u64,
    pub pty: ManifestPtyIdentity,
    pub size: ManifestPtySize,
    pub foreground_process_group: Option<u32>,
    pub terminal_revision: u64,
    pub history_generation: u64,
    pub exit: ExitDisposition,
    pub terminal_checkpoint: BodyDisposition,
    pub image_state: BodyDisposition,
    pub controller: ControllerDisposition,
    pub subscriptions: SubscriptionDisposition,
}

/// A registered Splint the source excluded from capture: no descriptor
/// crosses for it, only the evidence the target needs to reap its unreaped
/// child and account for its Dojo.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestExcludedSplint {
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    /// Only present when a live layout move changed the owning Dojo.
    /// The original slice need no longer have a corresponding layout node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_dojo_id: Option<DojoId>,
    pub splint_id: SplintId,
    pub incarnation: u64,
    pub child_pid: u32,
    /// The exit the source's actor already observed (and so reaped), if any.
    pub exit: Option<ManifestProcessExit>,
}

/// A trusted local Window whose continuation crosses the handoff: the
/// process its inherited pidfd (`ClientProcess(index)`) pins, and the old
/// connections a claim over its continuation channel (`Continuation(index)`)
/// may stand for.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestWindow {
    /// Dense from 0 across the manifest's Windows.
    pub index: u8,
    pub pid: u32,
    /// The process start time in clock ticks after boot, which tells the
    /// pinned process from a later one reusing its PID.
    pub start_time: u64,
    /// Device and inode of the executable the process ran when pinned.
    pub client_device: u64,
    pub client_inode: u64,
    /// The Window's old protocol connection IDs, ascending. No two Windows
    /// share one.
    pub old_connections: Vec<u64>,
}

/// A process exit: exactly one of an exit code or a terminating signal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ManifestProcessExit {
    pub(crate) fn is_valid(self) -> bool {
        match (self.code, self.signal) {
            (Some(code), None) => (0..=255).contains(&code),
            (None, Some(signal)) => (1..=127).contains(&signal),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPtyIdentity {
    pub child_pid: u32,
    pub process_group: u32,
    pub session_id: u32,
    pub master_slot: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPtySize {
    pub columns: u16,
    pub rows: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitDisposition {
    Running,
    Exited,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "disposition", content = "slot", rename_all = "snake_case")]
pub enum BodyDisposition {
    Descriptor(u16),
    NotPresent,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ControllerDisposition {
    Released,
    /// At the fence, the Window `window`'s old connection `connection` held
    /// the Splint's controller, which a valid resume claim may restore.
    HeldBy {
        window: u8,
        connection: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionDisposition {
    Dropped,
}

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("handoff manifest exceeds {MAX_HANDOFF_MANIFEST_BYTES} bytes")]
    TooLarge,
    #[error("handoff manifest encoding is malformed: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("handoff manifest encoding is not canonical")]
    NonCanonical,
    #[error("handoff manifest schema or negotiated versions are invalid")]
    InvalidSchema,
    #[error("handoff manifest identity or generation is invalid")]
    InvalidIdentity,
    #[error("handoff manifest collection bounds are invalid")]
    InvalidBounds,
    #[error("handoff manifest topology is invalid or duplicated")]
    InvalidTopology,
    #[error("handoff manifest descriptor set is invalid or incomplete")]
    InvalidDescriptors,
    #[error("handoff manifest PTY identity, dimensions, or runtime state is invalid")]
    InvalidRuntime,
    #[error("handoff manifest negotiated versions do not match authenticated capabilities")]
    CapabilityMismatch,
    #[error("handoff manifest executable evidence is invalid")]
    InvalidExecutables,
    #[error("handoff manifest installed prefix is invalid or does not name its executables")]
    InvalidInstallPrefix,
    #[error("forward and rollback manifests do not form one exact operation pair")]
    PairMismatch,
    #[error("handoff manifest Window records or held controllers are invalid")]
    InvalidWindows,
}

/// Encodes one validated manifest into its unique canonical JSON byte form.
///
/// Vector order is canonicalized before validation. This is an internal sealed
/// runtime ABI; it is not the public automation JSON schema.
///
/// # Errors
/// Rejects invalid fields or an encoded aggregate larger than the hard bound.
pub fn encode_manifest(manifest: &HandoffManifestV1) -> Result<Vec<u8>, ManifestError> {
    let mut canonical = manifest.clone();
    canonical.splints.sort_by_key(splint_sort_key);
    canonical
        .excluded_splints
        .sort_by_key(excluded_splint_sort_key);
    canonical.windows = canonical_windows(&canonical.windows);
    canonical.descriptors.sort_by_key(|entry| entry.slot);
    validate_manifest(&canonical)?;
    let bytes = serde_json::to_vec(&canonical)?;
    if bytes.len() > MAX_HANDOFF_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    Ok(bytes)
}

/// Decodes only the unique canonical representation and consumes every byte.
///
/// # Errors
/// Rejects oversized, malformed, noncanonical, unknown, or invalid content.
pub fn decode_manifest(bytes: &[u8]) -> Result<HandoffManifestV1, ManifestError> {
    if bytes.len() > MAX_HANDOFF_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let manifest: HandoffManifestV1 = serde_json::from_slice(bytes)?;
    if encode_manifest(&manifest)? != bytes {
        return Err(ManifestError::NonCanonical);
    }
    Ok(manifest)
}

/// Canonicalizes one paired manifest fixture without exposing the internal
/// manifest ABI to external integration tests.
///
/// # Errors
/// Returns a bounded diagnostic when either JSON value is malformed or the
/// decoded manifests do not form one exact forward/rollback pair.
#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub fn encode_manifest_pair_for_integration_test(
    forward: serde_json::Value,
    rollback: serde_json::Value,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let forward: HandoffManifestV1 = serde_json::from_value(forward)
        .map_err(|error| format!("invalid forward manifest fixture: {error}"))?;
    let rollback: HandoffManifestV1 = serde_json::from_value(rollback)
        .map_err(|error| format!("invalid rollback manifest fixture: {error}"))?;
    validate_manifest_pair(&forward, &rollback)
        .map_err(|error| format!("invalid manifest fixture pair: {error}"))?;
    let forward = encode_manifest(&forward).map_err(|error| error.to_string())?;
    let rollback = encode_manifest(&rollback).map_err(|error| error.to_string())?;
    Ok((forward, rollback))
}

/// Validates one complete body-free manifest without publishing partial state.
///
/// # Errors
/// Rejects any invalid schema, identity, topology, descriptor, runtime, or
/// executable evidence.
pub fn validate_manifest(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    if manifest.schema != HANDOFF_MANIFEST_SCHEMA_V1
        || manifest.handoff_id.bytes() == [0; 16]
        || manifest.private_protocol == 0
        || manifest.handoff_protocol == 0
        || manifest.terminal_checkpoint_schema == 0
        || manifest.descriptor_manifest_schema != HANDOFF_MANIFEST_SCHEMA_V1
    {
        return Err(ManifestError::InvalidSchema);
    }
    validate_generation(manifest.source_generation)?;
    validate_generation(manifest.target_generation)?;
    if manifest.source_generation == manifest.target_generation {
        return Err(ManifestError::InvalidIdentity);
    }
    validate_daemon_generations(manifest)?;
    validate_install_prefix_path(&manifest.install_prefix)
        .map_err(|_| ManifestError::InvalidInstallPrefix)?;
    if manifest.splints.len() > MAX_MANIFEST_SPLINTS
        || manifest.excluded_splints.len() > MAX_MANIFEST_SPLINTS
        || manifest.splints.len() + manifest.excluded_splints.len() > MAX_MANIFEST_SPLINTS
        || manifest.descriptors.len() > MAX_HANDOFF_DESCRIPTORS
        || manifest.windows.len() > MAX_MANIFEST_WINDOWS
        || manifest
            .windows
            .iter()
            .map(|window| window.old_connections.len())
            .sum::<usize>()
            > MAX_MANIFEST_WINDOW_CONNECTIONS
    {
        return Err(ManifestError::InvalidBounds);
    }
    validate_executable_pairs(manifest)?;
    validate_windows(manifest)?;
    validate_descriptors(manifest)?;
    validate_splints(manifest)?;
    match (manifest.kind, manifest.counterpart_manifest_slot) {
        (ManifestKind::Forward, HandoffDescriptorSlot::RollbackManifest)
        | (ManifestKind::Rollback, HandoffDescriptorSlot::CheckpointManifest) => Ok(()),
        _ => Err(ManifestError::InvalidDescriptors),
    }
}

/// Validates that forward and rollback manifests describe one exact reversible
/// pre-read operation.
///
/// # Errors
/// Rejects manifests that are individually invalid or differ in shared state,
/// descriptor assignment, executable evidence, or reversed generation binding.
pub fn validate_manifest_pair(
    forward: &HandoffManifestV1,
    rollback: &HandoffManifestV1,
) -> Result<(), ManifestError> {
    validate_manifest(forward)?;
    validate_manifest(rollback)?;
    let mut forward_splints = forward.splints.clone();
    let mut rollback_splints = rollback.splints.clone();
    forward_splints.sort_by_key(splint_sort_key);
    rollback_splints.sort_by_key(splint_sort_key);
    let mut forward_excluded = forward.excluded_splints.clone();
    let mut rollback_excluded = rollback.excluded_splints.clone();
    forward_excluded.sort_by_key(excluded_splint_sort_key);
    rollback_excluded.sort_by_key(excluded_splint_sort_key);
    let mut forward_descriptors = forward.descriptors.clone();
    let mut rollback_descriptors = rollback.descriptors.clone();
    forward_descriptors.sort_by_key(|entry| entry.slot);
    rollback_descriptors.sort_by_key(|entry| entry.slot);
    if forward.kind != ManifestKind::Forward
        || rollback.kind != ManifestKind::Rollback
        || forward.handoff_id != rollback.handoff_id
        || forward.topology_revision != rollback.topology_revision
        || forward.durable_state_generation != rollback.durable_state_generation
        || forward.private_protocol != rollback.private_protocol
        || forward.handoff_protocol != rollback.handoff_protocol
        || forward.terminal_checkpoint_schema != rollback.terminal_checkpoint_schema
        || forward.descriptor_manifest_schema != rollback.descriptor_manifest_schema
        || forward.source_generation != rollback.target_generation
        || forward.target_generation != rollback.source_generation
        || forward.source_daemon_generation != rollback.target_daemon_generation
        || forward.target_daemon_generation != rollback.source_daemon_generation
        || (forward.install_prefix != rollback.install_prefix
            && !(crate::package_provenance::is_nix_store_bin_prefix(&forward.install_prefix)
                && crate::package_provenance::is_nix_store_bin_prefix(&rollback.install_prefix)))
        || forward.executable_pairs != rollback.executable_pairs
        || forward_splints != rollback_splints
        || forward_excluded != rollback_excluded
        || canonical_windows(&forward.windows) != canonical_windows(&rollback.windows)
        || forward_descriptors != rollback_descriptors
    {
        return Err(ManifestError::PairMismatch);
    }
    Ok(())
}

fn validate_negotiated_contract(
    manifest: &HandoffManifestV1,
    negotiated: NegotiatedHandoff,
) -> Result<(), ManifestError> {
    let forward = GenerationEvidence {
        build_identity: negotiated.forward_build_identity.as_bytes(),
        build_version: ManifestBuildVersion::from_build_version(negotiated.forward_build_version),
    };
    let rollback = GenerationEvidence {
        build_identity: negotiated.rollback_build_identity.as_bytes(),
        build_version: ManifestBuildVersion::from_build_version(negotiated.rollback_build_version),
    };
    let generations_match = match manifest.kind {
        ManifestKind::Forward => {
            manifest.source_generation == rollback && manifest.target_generation == forward
        }
        ManifestKind::Rollback => {
            manifest.source_generation == forward && manifest.target_generation == rollback
        }
    };
    if !generations_match
        || manifest.private_protocol != negotiated.private_protocol
        || manifest.handoff_protocol != negotiated.handoff_protocol
        || manifest.terminal_checkpoint_schema != negotiated.terminal_checkpoint
        || manifest.descriptor_manifest_schema != negotiated.descriptor_manifest
    {
        return Err(ManifestError::CapabilityMismatch);
    }
    Ok(())
}

fn validate_generation(generation: GenerationEvidence) -> Result<(), ManifestError> {
    BuildIdentity::new(generation.build_identity).map_err(|_| ManifestError::InvalidIdentity)?;
    if generation.build_version.major == 0
        && generation.build_version.minor == 0
        && generation.build_version.patch == 0
    {
        return Err(ManifestError::InvalidIdentity);
    }
    Ok(())
}

/// A forward manifest moves to the next served generation and a rollback
/// manifest returns to the one before it; generation 0 is never served.
fn validate_daemon_generations(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    let (older, newer) = match manifest.kind {
        ManifestKind::Forward => (
            manifest.source_daemon_generation,
            manifest.target_daemon_generation,
        ),
        ManifestKind::Rollback => (
            manifest.target_daemon_generation,
            manifest.source_daemon_generation,
        ),
    };
    if older == 0 || older.checked_add(1) != Some(newer) {
        return Err(ManifestError::InvalidIdentity);
    }
    Ok(())
}

fn validate_executable_pairs(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    let pairs = &manifest.executable_pairs;
    validate_executable_pair(&pairs.forward)?;
    validate_executable_pair(&pairs.rollback)?;
    let generations_match = match manifest.kind {
        ManifestKind::Forward => {
            pairs.forward.generation == manifest.target_generation
                && pairs.rollback.generation == manifest.source_generation
        }
        ManifestKind::Rollback => {
            pairs.forward.generation == manifest.source_generation
                && pairs.rollback.generation == manifest.target_generation
        }
    };
    if !generations_match {
        return Err(ManifestError::InvalidExecutables);
    }
    Ok(())
}

fn validate_executable_pair(pair: &ManifestExecutablePair) -> Result<(), ManifestError> {
    validate_generation(pair.generation)?;
    validate_executable_image(&pair.daemon)?;
    validate_executable_image(&pair.client)?;
    if pair.daemon.snapshot_device == pair.client.snapshot_device
        && pair.daemon.snapshot_inode == pair.client.snapshot_inode
    {
        return Err(ManifestError::InvalidExecutables);
    }
    Ok(())
}

fn validate_executable_image(image: &ManifestExecutableImage) -> Result<(), ManifestError> {
    let required_seals = REQUIRED_EXECUTABLE_SEALS.bits();
    let regular_file = image.source_mode & UNIX_FILE_TYPE_MASK == UNIX_REGULAR_FILE;
    if image.source_device == 0
        || image.source_inode == 0
        || image.snapshot_device == 0
        || image.snapshot_inode == 0
        || image.source_owner_uid != packaged_owner_uid()
        || !regular_file
        || image.source_mode & 0o111 == 0
        || image.source_mode & 0o022 != 0
        || image.source_size == 0
        || image.source_size > MAX_EXECUTABLE_SNAPSHOT_BYTES
        || image.source_size != image.snapshot_size
        || (image.source_device == image.snapshot_device
            && image.source_inode == image.snapshot_inode)
        || image.source_sha256 == [0; 32]
        || image.source_sha256 != image.snapshot_sha256
        || image.snapshot_seals & required_seals != required_seals
    {
        return Err(ManifestError::InvalidExecutables);
    }
    Ok(())
}

/// Requires Window records indexed densely from 0, one per live process,
/// each with a start time, an executable identity, and a nonempty set of
/// nonzero connection IDs no other Window shares; and every held controller
/// to name one of its own Window's connections.
fn validate_windows(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    let mut indices = BTreeSet::new();
    let mut pids = HashSet::new();
    let mut connections = HashSet::new();
    for window in &manifest.windows {
        // Distinct indices below the record count are exactly 0..count.
        if usize::from(window.index) >= manifest.windows.len()
            || !indices.insert(window.index)
            || !is_linux_pid(window.pid)
            || !pids.insert(window.pid)
            || window.start_time == 0
            || window.client_device == 0
            || window.client_inode == 0
            || window.old_connections.is_empty()
            || !window
                .old_connections
                .iter()
                .all(|&connection| connection != 0 && connections.insert(connection))
        {
            return Err(ManifestError::InvalidWindows);
        }
    }
    let held = |window: u8, connection: u64| {
        manifest
            .windows
            .iter()
            .any(|record| record.index == window && record.old_connections.contains(&connection))
    };
    // A connection holds at most one controller lease, so no two Splints
    // may name the same held connection.
    let mut leases = HashSet::new();
    if manifest.splints.iter().any(|splint| {
        matches!(splint.controller, ControllerDisposition::HeldBy { window, connection }
            if !held(window, connection) || !leases.insert(connection))
    }) {
        return Err(ManifestError::InvalidWindows);
    }
    Ok(())
}

/// Requires the descriptor slots to be exactly the global slots plus those the
/// Splint and Window records reference: each Window owns exactly its
/// `ClientProcess(index)` and `Continuation(index)` slots, so a client role
/// without its Window record is unreferenced and rejected like any other.
fn validate_descriptors(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    let mut slots = BTreeSet::new();
    let mut descriptors = HashSet::new();
    for entry in &manifest.descriptors {
        if entry.inherited_fd < 3
            || entry.inherited_fd > MAX_INHERITED_FD
            || !slots.insert(entry.slot)
            || !descriptors.insert(entry.inherited_fd)
        {
            return Err(ManifestError::InvalidDescriptors);
        }
    }
    let mut expected = BTreeSet::from([
        HandoffDescriptorSlot::Listener,
        HandoffDescriptorSlot::ImageListener,
        HandoffDescriptorSlot::CheckpointManifest,
        HandoffDescriptorSlot::RollbackManifest,
        HandoffDescriptorSlot::ForwardClient,
        HandoffDescriptorSlot::RollbackDaemon,
        HandoffDescriptorSlot::RollbackClient,
    ]);
    for splint in &manifest.splints {
        expected.insert(HandoffDescriptorSlot::PtyMaster(splint.pty.master_slot));
        if let BodyDisposition::Descriptor(slot) = splint.terminal_checkpoint {
            expected.insert(HandoffDescriptorSlot::TerminalCheckpoint(slot));
        }
        if let BodyDisposition::Descriptor(slot) = splint.image_state {
            expected.insert(HandoffDescriptorSlot::ImageState(slot));
        }
    }
    for window in &manifest.windows {
        expected.insert(HandoffDescriptorSlot::ClientProcess(window.index));
        expected.insert(HandoffDescriptorSlot::Continuation(window.index));
    }
    if slots != expected {
        return Err(ManifestError::InvalidDescriptors);
    }
    Ok(())
}

fn validate_splints(manifest: &HandoffManifestV1) -> Result<(), ManifestError> {
    let descriptor_slots = manifest
        .descriptors
        .iter()
        .map(|entry| entry.slot)
        .collect::<BTreeSet<_>>();
    let mut splint_ids = HashSet::new();
    // One process can lead only one PTY session, so two records naming the
    // same child would let one inherited PTY authority stand for two Splints.
    let mut child_pids = HashSet::new();
    let mut dojo_lairs = BTreeMap::new();
    let mut lairs = HashSet::new();
    let mut dojos = HashSet::new();
    let mut pty_slots = BTreeSet::new();
    let mut checkpoint_slots = BTreeSet::new();
    let mut image_slots = BTreeSet::new();

    for splint in &manifest.splints {
        lairs.insert(splint.lair_id);
        dojos.insert(splint.dojo_id);
        if !splint_ids.insert(splint.splint_id)
            || !child_pids.insert(splint.pty.child_pid)
            || dojo_lairs
                .insert(splint.dojo_id, splint.lair_id)
                .is_some_and(|lair| lair != splint.lair_id)
        {
            return Err(ManifestError::InvalidTopology);
        }
        let pty_slot = HandoffDescriptorSlot::PtyMaster(splint.pty.master_slot);
        if !pty_slots.insert(pty_slot) || !descriptor_slots.contains(&pty_slot) {
            return Err(ManifestError::InvalidDescriptors);
        }
        let BodyDisposition::Descriptor(checkpoint_slot) = splint.terminal_checkpoint else {
            return Err(ManifestError::InvalidRuntime);
        };
        let checkpoint_slot = HandoffDescriptorSlot::TerminalCheckpoint(checkpoint_slot);
        if !checkpoint_slots.insert(checkpoint_slot) || !descriptor_slots.contains(&checkpoint_slot)
        {
            return Err(ManifestError::InvalidDescriptors);
        }
        match splint.image_state {
            BodyDisposition::NotPresent => {}
            BodyDisposition::Descriptor(_)
                if manifest.terminal_checkpoint_schema
                    >= splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2 =>
            {
                return Err(ManifestError::InvalidRuntime);
            }
            BodyDisposition::Descriptor(slot) => {
                let slot = HandoffDescriptorSlot::ImageState(slot);
                if !image_slots.insert(slot) || !descriptor_slots.contains(&slot) {
                    return Err(ManifestError::InvalidDescriptors);
                }
            }
            BodyDisposition::Unsupported => return Err(ManifestError::InvalidRuntime),
        }
        if splint.incarnation == 0
            || !is_linux_pid(splint.pty.child_pid)
            || splint.pty.child_pid != splint.pty.process_group
            || splint.pty.child_pid != splint.pty.session_id
            || splint.size.columns == 0
            || splint.size.rows == 0
            || splint.history_generation == 0
            || splint.exit != ExitDisposition::Running
            || splint
                .foreground_process_group
                .is_some_and(|group| !is_linux_pid(group))
        {
            return Err(ManifestError::InvalidRuntime);
        }
    }
    // An excluded Splint shares the carried Splints' identity and PID
    // namespaces: no overlap, no duplicate, and one Lair per Dojo across both.
    for excluded in &manifest.excluded_splints {
        lairs.insert(excluded.lair_id);
        dojos.insert(excluded.dojo_id);
        if !splint_ids.insert(excluded.splint_id)
            || !child_pids.insert(excluded.child_pid)
            || dojo_lairs
                .insert(excluded.dojo_id, excluded.lair_id)
                .is_some_and(|lair| lair != excluded.lair_id)
        {
            return Err(ManifestError::InvalidTopology);
        }
        if excluded.incarnation == 0
            || !is_linux_pid(excluded.child_pid)
            || excluded.exit.is_some_and(|exit| !exit.is_valid())
        {
            return Err(ManifestError::InvalidRuntime);
        }
    }
    if lairs.len() > MAX_MANIFEST_LAIRS || dojos.len() > MAX_MANIFEST_DOJOS {
        return Err(ManifestError::InvalidBounds);
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TEST_PACKAGED_OWNER_UID: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

/// The owner every packaged executable source has: root.
///
/// Unit tests cannot create root-owned executables, so a unit test may name
/// its own uid on its own thread through [`PackagedOwnerOverride`], and an
/// `integration-test` build reads one from
/// [`crate::integration_test_seams::PACKAGED_OWNER_UID_ENV`], so an exec
/// test's real candidate can adopt executables the test owns. Only those
/// builds have a seam (Plan 0061 D9); no packaged daemon does.
fn packaged_owner_uid() -> u32 {
    #[cfg(test)]
    if let Some(uid) = TEST_PACKAGED_OWNER_UID.with(std::cell::Cell::get) {
        return uid;
    }
    #[cfg(feature = "integration-test")]
    if let Some(uid) = crate::integration_test_seams::packaged_owner_uid_override() {
        return uid;
    }
    PACKAGED_OWNER_UID
}

/// While held, manifest validation on this thread accepts executables owned
/// by the test's own uid in place of root.
#[cfg(test)]
pub(crate) struct PackagedOwnerOverride(());

#[cfg(test)]
impl PackagedOwnerOverride {
    pub(crate) fn current_user() -> Self {
        let uid = rustix::process::geteuid().as_raw();
        TEST_PACKAGED_OWNER_UID.with(|owner| owner.set(Some(uid)));
        Self(())
    }
}

#[cfg(test)]
impl Drop for PackagedOwnerOverride {
    fn drop(&mut self) {
        TEST_PACKAGED_OWNER_UID.with(|owner| owner.set(None));
    }
}

/// Whether a decoded identifier names a positive Linux PID, the only values a
/// restored PTY identity can carry.
fn is_linux_pid(raw: u32) -> bool {
    i32::try_from(raw).is_ok_and(|pid| pid > 0)
}

/// Window records in canonical order: by index, each with ascending
/// connection IDs.
fn canonical_windows(windows: &[ManifestWindow]) -> Vec<ManifestWindow> {
    let mut canonical = windows.to_vec();
    canonical.sort_by_key(|window| window.index);
    for window in &mut canonical {
        window.old_connections.sort_unstable();
    }
    canonical
}

fn excluded_splint_sort_key(splint: &ManifestExcludedSplint) -> (String, String, String) {
    (
        splint.lair_id.to_string(),
        splint.dojo_id.to_string(),
        splint.splint_id.to_string(),
    )
}

fn splint_sort_key(splint: &ManifestSplint) -> (String, String, String) {
    (
        splint.lair_id.to_string(),
        splint.dojo_id.to_string(),
        splint.splint_id.to_string(),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use crate::{
        executable_snapshot::{
            ExecutableSnapshotPolicy, ExecutableSourcePair, HandoffExecutableSnapshots,
            RetainedRollbackExecutables,
        },
        handoff_checkpoint::{LinkedCheckpointBody, SealedCheckpointBody},
        handoff_compatibility::{HandoffCapabilities, VersionRange},
    };
    use splinterm_terminal::{TERMINAL_CHECKPOINT_SCHEMA_V2, Terminal, TerminalConfig};

    use super::*;

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct SnapshotFixture {
        directory: PathBuf,
        /// The installed prefix both pairs were captured from.
        prefix: PathBuf,
        snapshots: HandoffExecutableSnapshots,
    }

    impl SnapshotFixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "splinterd-handoff-manifest-{}-{unique}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&directory).unwrap();
            let prefix = directory.join("bin");
            let policy = ExecutableSnapshotPolicy {
                expected_owner_uid: rustix::process::geteuid().as_raw(),
            };
            // As in a package upgrade, the forward pair replaces the rollback
            // pair at the same installed paths after the rollback capture.
            let rollback = install_pair(&prefix);
            let rollback =
                RetainedRollbackExecutables::capture_declared_for_test(&rollback, policy).unwrap();
            let forward = install_pair(&prefix);
            let snapshots =
                HandoffExecutableSnapshots::materialize(&forward, &rollback, policy).unwrap();
            Self {
                directory,
                prefix,
                snapshots,
            }
        }
    }

    impl Drop for SnapshotFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    /// Installs a pair in `prefix` by rename, replacing any earlier pair with
    /// new inodes.
    fn install_pair(prefix: &Path) -> ExecutableSourcePair {
        fs::create_dir_all(prefix).unwrap();
        let daemon = prefix.join("splinterd");
        let client = prefix.join("splinterm");
        for (path, bytes) in [
            (&daemon, b"daemon".as_slice()),
            (&client, b"client".as_slice()),
        ] {
            let staged = path.with_extension("staged");
            fs::write(&staged, bytes).unwrap();
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&staged, path).unwrap();
        }
        ExecutableSourcePair::new(daemon, client).unwrap()
    }

    fn range() -> VersionRange {
        version_range(1, 1)
    }

    fn version_range(minimum: u16, maximum: u16) -> VersionRange {
        VersionRange::new(minimum, maximum).unwrap()
    }

    fn test_capabilities() -> HandoffCapabilities {
        HandoffCapabilities {
            private_protocol: range(),
            handoff_protocol: range(),
            terminal_checkpoint: range(),
            descriptor_manifest: range(),
        }
    }

    /// The package-derived identity of test build `0.2.<patch>`, so test
    /// provenance binds the exact capability ranges of [`preflight`].
    fn test_identity(patch: u16) -> BuildIdentity {
        crate::package_provenance::test_pair_build_identity(
            BuildVersion::new(0, 2, patch),
            test_capabilities(),
        )
    }

    fn preflight(pair: &SealedExecutablePair, patch: u16) -> ExecutablePairPreflight {
        ExecutablePairPreflight {
            pair_build_identity: test_identity(patch),
            pair_build_version: BuildVersion::new(0, 2, patch),
            capabilities: test_capabilities(),
            snapshots: ExecutablePairBinding::from_snapshots(pair),
        }
    }

    fn generation(patch: u16) -> GenerationEvidence {
        GenerationEvidence {
            build_identity: test_identity(patch).as_bytes(),
            build_version: ManifestBuildVersion {
                major: 0,
                minor: 2,
                patch,
            },
        }
    }

    fn image(byte: u8) -> ManifestExecutableImage {
        ManifestExecutableImage {
            source_device: u64::from(byte),
            source_inode: u64::from(byte) + 10,
            source_owner_uid: 0,
            source_mode: UNIX_REGULAR_FILE | 0o755,
            source_size: 1024,
            source_sha256: [byte; 32],
            snapshot_device: u64::from(byte) + 20,
            snapshot_inode: u64::from(byte) + 30,
            snapshot_size: 1024,
            snapshot_sha256: [byte; 32],
            snapshot_seals: REQUIRED_EXECUTABLE_SEALS.bits(),
        }
    }

    fn manifest(kind: ManifestKind) -> HandoffManifestV1 {
        let source = generation(1);
        let target = generation(2);
        let splint = ManifestSplint {
            lair_id: LairId::new(),
            dojo_id: DojoId::new(),
            workload_dojo_id: None,
            splint_id: SplintId::new(),
            incarnation: 1,
            pty: ManifestPtyIdentity {
                child_pid: 42,
                process_group: 42,
                session_id: 42,
                master_slot: 0,
            },
            size: ManifestPtySize {
                columns: 80,
                rows: 24,
                pixel_width: 800,
                pixel_height: 480,
            },
            foreground_process_group: Some(42),
            terminal_revision: 7,
            history_generation: 3,
            exit: ExitDisposition::Running,
            terminal_checkpoint: BodyDisposition::Descriptor(0),
            image_state: BodyDisposition::NotPresent,
            controller: ControllerDisposition::Released,
            subscriptions: SubscriptionDisposition::Dropped,
        };
        let descriptors = [
            HandoffDescriptorSlot::Listener,
            HandoffDescriptorSlot::ImageListener,
            HandoffDescriptorSlot::CheckpointManifest,
            HandoffDescriptorSlot::RollbackManifest,
            HandoffDescriptorSlot::ForwardClient,
            HandoffDescriptorSlot::RollbackDaemon,
            HandoffDescriptorSlot::RollbackClient,
            HandoffDescriptorSlot::PtyMaster(0),
            HandoffDescriptorSlot::TerminalCheckpoint(0),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, slot)| ManifestDescriptor {
            slot,
            inherited_fd: u32::try_from(index).unwrap() + 20,
        })
        .collect();
        HandoffManifestV1 {
            schema: 1,
            kind,
            handoff_id: HandoffId::new([9; 16]).unwrap(),
            source_generation: source,
            target_generation: target,
            source_daemon_generation: 1,
            target_daemon_generation: 2,
            topology_revision: 4,
            durable_state_generation: 4,
            private_protocol: splinterm_protocol::PROTOCOL_VERSION,
            handoff_protocol: 1,
            terminal_checkpoint_schema: 1,
            descriptor_manifest_schema: 1,
            install_prefix: PathBuf::from("/usr/bin"),
            executable_pairs: ExecutablePairSetEvidence {
                forward: ManifestExecutablePair {
                    daemon: image(2),
                    client: image(3),
                    generation: target,
                },
                rollback: ManifestExecutablePair {
                    daemon: image(4),
                    client: image(5),
                    generation: source,
                },
            },
            counterpart_manifest_slot: match kind {
                ManifestKind::Forward => HandoffDescriptorSlot::RollbackManifest,
                ManifestKind::Rollback => HandoffDescriptorSlot::CheckpointManifest,
            },
            splints: vec![splint],
            excluded_splints: Vec::new(),
            windows: Vec::new(),
            descriptors,
        }
    }

    fn pair() -> (HandoffManifestV1, HandoffManifestV1) {
        let forward = manifest(ManifestKind::Forward);
        let mut rollback = forward.clone();
        rollback.kind = ManifestKind::Rollback;
        rollback.counterpart_manifest_slot = HandoffDescriptorSlot::CheckpointManifest;
        std::mem::swap(
            &mut rollback.source_generation,
            &mut rollback.target_generation,
        );
        std::mem::swap(
            &mut rollback.source_daemon_generation,
            &mut rollback.target_daemon_generation,
        );
        (forward, rollback)
    }

    #[test]
    fn descriptor_slot_wire_names_and_order_are_stable() {
        use HandoffDescriptorSlot::{
            CheckpointManifest, ClientProcess, Continuation, ForwardClient, ImageListener,
            ImageState, Listener, PtyMaster, RollbackClient, RollbackDaemon, RollbackManifest,
            TerminalCheckpoint,
        };
        // Another daemon generation reads these bytes, so names and order are ABI.
        let slots = [
            PtyMaster(1),
            Listener,
            ImageListener,
            CheckpointManifest,
            RollbackManifest,
            TerminalCheckpoint(2),
            ImageState(3),
            ForwardClient,
            RollbackDaemon,
            RollbackClient,
            ClientProcess(4),
            Continuation(5),
        ];
        let encoded = slots
            .iter()
            .map(|slot| serde_json::to_string(slot).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            encoded,
            [
                r#"{"role":"pty_master","index":1}"#,
                r#"{"role":"listener"}"#,
                r#"{"role":"image_listener"}"#,
                r#"{"role":"checkpoint_manifest"}"#,
                r#"{"role":"rollback_manifest"}"#,
                r#"{"role":"terminal_checkpoint","index":2}"#,
                r#"{"role":"image_state","index":3}"#,
                r#"{"role":"forward_client"}"#,
                r#"{"role":"rollback_daemon"}"#,
                r#"{"role":"rollback_client"}"#,
                r#"{"role":"client_process","index":4}"#,
                r#"{"role":"continuation","index":5}"#,
            ]
        );
        assert!(slots.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn with_splint_count(count: usize) -> HandoffManifestV1 {
        let mut manifest = manifest(ManifestKind::Forward);
        let template = manifest.splints[0].clone();
        manifest.splints.clear();
        manifest.descriptors.retain(|entry| {
            !matches!(
                entry.slot,
                HandoffDescriptorSlot::PtyMaster(_) | HandoffDescriptorSlot::TerminalCheckpoint(_)
            )
        });
        for index in 0..count {
            let slot = u16::try_from(index).unwrap();
            let mut splint = template.clone();
            splint.splint_id = SplintId::new();
            splint.incarnation = u64::try_from(index).unwrap() + 1;
            splint.pty.child_pid = u32::try_from(index).unwrap() + 100;
            splint.pty.process_group = splint.pty.child_pid;
            splint.pty.session_id = splint.pty.child_pid;
            splint.pty.master_slot = slot;
            splint.terminal_checkpoint = BodyDisposition::Descriptor(slot);
            manifest.splints.push(splint);
            manifest.descriptors.push(ManifestDescriptor {
                slot: HandoffDescriptorSlot::PtyMaster(slot),
                inherited_fd: u32::try_from(index * 2).unwrap() + 1000,
            });
            manifest.descriptors.push(ManifestDescriptor {
                slot: HandoffDescriptorSlot::TerminalCheckpoint(slot),
                inherited_fd: u32::try_from(index * 2).unwrap() + 1001,
            });
        }
        manifest
    }

    #[test]
    fn canonical_round_trip_and_pair_validation() {
        let (mut forward, rollback) = pair();
        forward.descriptors.reverse();
        let bytes = encode_manifest(&forward).unwrap();
        let decoded = decode_manifest(&bytes).unwrap();
        validate_manifest_pair(&decoded, &rollback).unwrap();
        assert_eq!(encode_manifest(&decoded).unwrap(), bytes);
    }

    #[test]
    fn parent_owned_schema_v2_checkpoint_link_closes_the_body_free_manifest() {
        for schema in [
            TERMINAL_CHECKPOINT_SCHEMA_V2,
            splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3,
        ] {
            let bytes = Terminal::new(8, 3, TerminalConfig::default())
                .encode_checkpoint_for_schema(schema)
                .unwrap();
            let linked =
                LinkedCheckpointBody::new(0, SealedCheckpointBody::seal(&bytes).unwrap()).unwrap();
            let mut manifest = manifest(ManifestKind::Forward);
            manifest.terminal_checkpoint_schema = schema;
            manifest.splints[0].terminal_checkpoint = linked.terminal_disposition();
            manifest.splints[0].image_state = linked.image_disposition();
            let linked_descriptor = linked
                .manifest_descriptor(manifest.terminal_checkpoint_schema)
                .unwrap();
            let linked_raw = linked_descriptor.inherited_fd;
            for (index, descriptor) in manifest.descriptors.iter_mut().enumerate() {
                descriptor.inherited_fd = u32::try_from(index).unwrap() + 1000;
                if descriptor.slot == HandoffDescriptorSlot::TerminalCheckpoint(0) {
                    *descriptor = linked_descriptor;
                } else if descriptor.inherited_fd == linked_raw {
                    descriptor.inherited_fd += 100;
                }
            }
            validate_manifest(&manifest).unwrap();
            assert!(decode_manifest(&encode_manifest(&manifest).unwrap()).is_ok());
            linked.verify().unwrap();
        }
    }

    #[test]
    fn schema_v2_rejects_a_redundant_separate_image_descriptor() {
        let mut manifest = manifest(ManifestKind::Forward);
        manifest.terminal_checkpoint_schema = TERMINAL_CHECKPOINT_SCHEMA_V2;
        manifest.splints[0].image_state = BodyDisposition::Descriptor(7);
        manifest.descriptors.push(ManifestDescriptor {
            slot: HandoffDescriptorSlot::ImageState(7),
            inherited_fd: 77,
        });
        assert!(matches!(
            validate_manifest(&manifest),
            Err(ManifestError::InvalidRuntime)
        ));
    }

    #[test]
    fn accepts_idle_daemon_and_fresh_zero_revisions() {
        let mut idle = manifest(ManifestKind::Forward);
        idle.topology_revision = 0;
        idle.durable_state_generation = 0;
        idle.splints.clear();
        idle.descriptors.retain(|entry| {
            !matches!(
                entry.slot,
                HandoffDescriptorSlot::PtyMaster(_) | HandoffDescriptorSlot::TerminalCheckpoint(_)
            )
        });
        validate_manifest(&idle).unwrap();
        assert!(decode_manifest(&encode_manifest(&idle).unwrap()).is_ok());

        let mut fresh_terminal = manifest(ManifestKind::Forward);
        fresh_terminal.splints[0].terminal_revision = 0;
        validate_manifest(&fresh_terminal).unwrap();
    }

    #[test]
    fn executable_evidence_binds_exact_snapshots_and_preflight_reports() {
        let fixture = SnapshotFixture::new();
        let reports = SealedPreflightReports {
            forward: preflight(fixture.snapshots.forward(), 1),
            rollback: preflight(fixture.snapshots.rollback(), 2),
        };
        let evidence =
            ExecutablePairSetEvidence::from_verified(&fixture.snapshots, &reports).unwrap();
        evidence
            .validate_against(&fixture.snapshots, &reports)
            .unwrap();

        let mut substituted_report = reports;
        substituted_report.forward.snapshots =
            ExecutablePairBinding::from_snapshots(fixture.snapshots.rollback());
        assert!(matches!(
            ExecutablePairSetEvidence::from_verified(&fixture.snapshots, &substituted_report),
            Err(ManifestError::InvalidExecutables)
        ));

        let mut substituted_evidence = evidence;
        substituted_evidence.forward.daemon.snapshot_sha256[0] ^= 1;
        assert!(matches!(
            substituted_evidence.validate_against(&fixture.snapshots, &reports),
            Err(ManifestError::InvalidExecutables)
        ));
    }

    #[test]
    fn authenticated_negotiation_binds_every_generation_and_version_without_downgrade() {
        let fixture = SnapshotFixture::new();
        let reports = SealedPreflightReports {
            forward: preflight(fixture.snapshots.forward(), 2),
            rollback: preflight(fixture.snapshots.rollback(), 1),
        };
        let running = RunningHandoffGeneration {
            build_identity: reports.rollback.pair_build_identity,
            build_version: reports.rollback.pair_build_version,
            capabilities: reports.rollback.capabilities,
        };
        let negotiated = negotiate_handoff(
            running,
            reports.forward,
            reports.rollback,
            &fixture.snapshots,
        )
        .unwrap();
        let provenance = ValidatedHandoffPackageProvenance::from_verified_for_test(
            &fixture.snapshots,
            reports.forward,
            reports.rollback,
        );
        let mut baseline = manifest(ManifestKind::Forward);
        baseline.private_protocol = 1;
        baseline.install_prefix.clone_from(&fixture.prefix);
        validate_negotiated_contract(&baseline, negotiated).unwrap();

        for mutate in [
            (|manifest: &mut HandoffManifestV1| manifest.private_protocol = 2)
                as fn(&mut HandoffManifestV1),
            |manifest| manifest.handoff_protocol = 2,
            |manifest| manifest.terminal_checkpoint_schema = 2,
            |manifest| manifest.descriptor_manifest_schema = 2,
        ] {
            let mut invalid = baseline.clone();
            mutate(&mut invalid);
            assert!(matches!(
                validate_negotiated_contract(&invalid, negotiated),
                Err(ManifestError::CapabilityMismatch)
            ));
        }

        let mut incompatible = reports;
        incompatible.forward.capabilities.private_protocol = version_range(2, 2);
        assert!(matches!(
            baseline.validate_authority_against(
                running,
                &fixture.snapshots,
                &incompatible,
                &provenance,
            ),
            Err(ManifestError::CapabilityMismatch)
        ));

        let mut downgrade = reports;
        downgrade.forward.capabilities.private_protocol = version_range(1, 2);
        downgrade.rollback.capabilities.private_protocol = version_range(1, 2);
        let mut broader_running = running;
        broader_running.capabilities.private_protocol = version_range(1, 2);
        assert!(matches!(
            baseline.validate_authority_against(
                broader_running,
                &fixture.snapshots,
                &downgrade,
                &provenance,
            ),
            Err(ManifestError::CapabilityMismatch)
        ));
    }

    #[test]
    fn running_capabilities_must_equal_the_authenticated_rollback_report() {
        let fixture = SnapshotFixture::new();
        // Both generations advertise private protocols 1..=2, and their
        // package identities bind those ranges.
        let widened = |pair: &SealedExecutablePair, patch: u16| {
            let mut report = preflight(pair, patch);
            report.capabilities.private_protocol = version_range(1, 2);
            report.pair_build_identity = crate::package_provenance::test_pair_build_identity(
                report.pair_build_version,
                report.capabilities,
            );
            report
        };
        let reports = SealedPreflightReports {
            forward: widened(fixture.snapshots.forward(), 2),
            rollback: widened(fixture.snapshots.rollback(), 1),
        };
        let provenance = ValidatedHandoffPackageProvenance::from_verified_for_test(
            &fixture.snapshots,
            reports.forward,
            reports.rollback,
        );
        let mut manifest = manifest(ManifestKind::Forward);
        manifest.private_protocol = 1;
        manifest.install_prefix.clone_from(&fixture.prefix);
        manifest.source_generation = GenerationEvidence::from_preflight(reports.rollback);
        manifest.target_generation = GenerationEvidence::from_preflight(reports.forward);
        manifest.executable_pairs.forward.generation = manifest.target_generation;
        manifest.executable_pairs.rollback.generation = manifest.source_generation;
        let running = RunningHandoffGeneration {
            build_identity: reports.rollback.pair_build_identity,
            build_version: reports.rollback.pair_build_version,
            capabilities: reports.rollback.capabilities,
        };

        // A copied running value keeps the identity and version but narrows
        // the range, which would negotiate protocol 1 to match the manifest.
        let mut narrowed = running;
        narrowed.capabilities.private_protocol = version_range(1, 1);
        assert_eq!(
            negotiate_handoff(
                narrowed,
                reports.forward,
                reports.rollback,
                &fixture.snapshots
            )
            .unwrap()
            .private_protocol,
            1
        );
        assert!(matches!(
            manifest.validate_authority_against(
                narrowed,
                &fixture.snapshots,
                &reports,
                &provenance,
            ),
            Err(ManifestError::CapabilityMismatch)
        ));

        // The authentic running value negotiates protocol 2, so the downgraded
        // manifest is refused, while a manifest at 2 passes negotiation and
        // fails only at the executable evidence this fixture cannot satisfy.
        assert!(matches!(
            manifest
                .validate_authority_against(running, &fixture.snapshots, &reports, &provenance,),
            Err(ManifestError::CapabilityMismatch)
        ));
        manifest.private_protocol = 2;
        assert!(matches!(
            manifest
                .validate_authority_against(running, &fixture.snapshots, &reports, &provenance,),
            Err(ManifestError::InvalidExecutables)
        ));
    }

    #[test]
    fn the_installed_prefix_is_canonical_required_and_names_both_pairs() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let oversized = format!(
            "/{}",
            "a".repeat(crate::install_prefix::MAX_INSTALL_PREFIX_BYTES)
        );
        for invalid in [
            PathBuf::new(),
            PathBuf::from("/"),
            PathBuf::from("usr/bin"),
            PathBuf::from("/usr/bin/"),
            PathBuf::from("/usr//bin"),
            PathBuf::from("/usr/./bin"),
            PathBuf::from("/usr/../bin"),
            PathBuf::from(oversized),
            PathBuf::from(OsStr::from_bytes(b"/usr/b\0in")),
        ] {
            let mut manifest = manifest(ManifestKind::Forward);
            manifest.install_prefix = invalid;
            assert!(
                matches!(
                    validate_manifest(&manifest),
                    Err(ManifestError::InvalidInstallPrefix)
                ),
                "accepted {:?}",
                manifest.install_prefix
            );
        }

        // The field is required: a manifest without it does not decode.
        let mut value = serde_json::to_value(manifest(ManifestKind::Forward)).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("install_prefix")
            .unwrap();
        assert!(matches!(
            decode_manifest(&serde_json::to_vec(&value).unwrap()),
            Err(ManifestError::Encoding(_))
        ));

        let fixture = SnapshotFixture::new();
        let reports = SealedPreflightReports {
            forward: preflight(fixture.snapshots.forward(), 2),
            rollback: preflight(fixture.snapshots.rollback(), 1),
        };
        let running = RunningHandoffGeneration {
            build_identity: reports.rollback.pair_build_identity,
            build_version: reports.rollback.pair_build_version,
            capabilities: reports.rollback.capabilities,
        };
        let provenance = ValidatedHandoffPackageProvenance::from_verified_for_test(
            &fixture.snapshots,
            reports.forward,
            reports.rollback,
        );
        let mut manifest = manifest(ManifestKind::Forward);
        manifest.private_protocol = 1;
        // Neither another installation nor a directory above the pairs names
        // both sealed pairs' sources.
        for elsewhere in [PathBuf::from("/usr/bin"), fixture.directory.clone()] {
            manifest.install_prefix = elsewhere;
            assert!(matches!(
                manifest.validate_authority_against(
                    running,
                    &fixture.snapshots,
                    &reports,
                    &provenance,
                ),
                Err(ManifestError::InvalidInstallPrefix)
            ));
        }
        // The capturing prefix passes, leaving only the fixture's synthetic
        // image evidence to refuse.
        manifest.install_prefix.clone_from(&fixture.prefix);
        assert!(matches!(
            manifest.validate_authority_against(running, &fixture.snapshots, &reports, &provenance),
            Err(ManifestError::InvalidExecutables)
        ));
    }

    #[test]
    fn rejects_noncanonical_truncated_trailing_unknown_and_oversized_input() {
        let bytes = encode_manifest(&manifest(ManifestKind::Forward)).unwrap();
        let mut whitespace = bytes.clone();
        whitespace.push(b'\n');
        assert!(matches!(
            decode_manifest(&whitespace),
            Err(ManifestError::NonCanonical)
        ));
        assert!(decode_manifest(&bytes[..bytes.len() - 1]).is_err());
        let mut trailing = bytes.clone();
        trailing.push(b'x');
        assert!(decode_manifest(&trailing).is_err());
        let unknown = String::from_utf8(bytes.clone())
            .unwrap()
            .replacen('{', "{\"unknown\":1,", 1);
        assert!(decode_manifest(unknown.as_bytes()).is_err());
        assert!(matches!(
            decode_manifest(&vec![b'x'; MAX_HANDOFF_MANIFEST_BYTES + 1]),
            Err(ManifestError::TooLarge)
        ));
    }

    #[test]
    fn exact_collection_bound_is_encodable_and_excess_fails_before_encoding() {
        let maximum = with_splint_count(MAX_MANIFEST_SPLINTS);
        let bytes = encode_manifest(&maximum).unwrap();
        assert!(bytes.len() < MAX_HANDOFF_MANIFEST_BYTES);
        assert_eq!(
            decode_manifest(&bytes).unwrap().splints.len(),
            MAX_MANIFEST_SPLINTS
        );

        let excessive = with_splint_count(MAX_MANIFEST_SPLINTS + 1);
        assert!(matches!(
            encode_manifest(&excessive),
            Err(ManifestError::InvalidBounds)
        ));

        let mut excessive_descriptors = manifest(ManifestKind::Forward);
        for index in 0..=MAX_HANDOFF_DESCRIPTORS {
            excessive_descriptors.descriptors.push(ManifestDescriptor {
                slot: HandoffDescriptorSlot::PtyMaster(u16::try_from(index).unwrap()),
                inherited_fd: u32::try_from(index).unwrap() + 10_000,
            });
        }
        assert!(matches!(
            validate_manifest(&excessive_descriptors),
            Err(ManifestError::InvalidBounds)
        ));

        // Workspaces have no separate count limit in a handoff.
        let mut many_lairs = with_splint_count(65);
        for splint in &mut many_lairs.splints {
            splint.lair_id = LairId::new();
            splint.dojo_id = DojoId::new();
        }
        validate_manifest(&many_lairs).unwrap();
    }

    #[test]
    fn every_truncation_and_single_byte_mutation_fails_or_is_separately_canonical() {
        let bytes = encode_manifest(&manifest(ManifestKind::Forward)).unwrap();
        for length in 0..bytes.len() {
            assert!(
                decode_manifest(&bytes[..length]).is_err(),
                "length {length}"
            );
        }
        for index in 0..bytes.len() {
            let mut mutated = bytes.clone();
            mutated[index] ^= 1;
            if let Ok(decoded) = decode_manifest(&mutated) {
                assert_eq!(encode_manifest(&decoded).unwrap(), mutated, "index {index}");
            }
        }
        let unknown_kind =
            String::from_utf8(bytes)
                .unwrap()
                .replacen("\"forward\"", "\"sideways\"", 1);
        assert!(decode_manifest(unknown_kind.as_bytes()).is_err());
    }

    #[test]
    fn rejects_schema_identity_and_generation_mutations() {
        let baseline = manifest(ManifestKind::Forward);
        for mutate in [
            (|manifest: &mut HandoffManifestV1| manifest.schema = 2) as fn(&mut HandoffManifestV1),
            |manifest| manifest.handoff_id = HandoffId([0; 16]),
            |manifest| manifest.private_protocol = 0,
            |manifest| manifest.handoff_protocol = 0,
            |manifest| manifest.terminal_checkpoint_schema = 0,
            |manifest| manifest.descriptor_manifest_schema = 2,
            |manifest| manifest.source_generation.build_identity = [0; 32],
            |manifest| manifest.target_generation.build_identity = [0; 32],
            |manifest| {
                manifest.source_generation.build_version = ManifestBuildVersion {
                    major: 0,
                    minor: 0,
                    patch: 0,
                };
            },
            |manifest| manifest.source_generation = manifest.target_generation,
            |manifest| manifest.counterpart_manifest_slot = HandoffDescriptorSlot::Listener,
            |manifest| manifest.source_daemon_generation = 0,
            |manifest| manifest.target_daemon_generation = 3,
            |manifest| manifest.target_daemon_generation = manifest.source_daemon_generation,
            |manifest| {
                std::mem::swap(
                    &mut manifest.source_daemon_generation,
                    &mut manifest.target_daemon_generation,
                );
            },
            |manifest| {
                manifest.source_daemon_generation = u64::MAX;
                manifest.target_daemon_generation = 0;
            },
        ] {
            let mut invalid = baseline.clone();
            mutate(&mut invalid);
            assert!(validate_manifest(&invalid).is_err());
        }
    }

    #[test]
    fn rejects_every_executable_identity_authority_and_seal_corruption() {
        let baseline = manifest(ManifestKind::Forward);
        for mutate in [
            (|image: &mut ManifestExecutableImage| image.source_device = 0)
                as fn(&mut ManifestExecutableImage),
            |image| image.source_inode = 0,
            |image| image.source_owner_uid = 1000,
            |image| image.source_mode = 0o755,
            |image| image.source_mode &= !0o111,
            |image| image.source_mode |= 0o022,
            |image| image.source_size = 0,
            |image| image.source_size = MAX_EXECUTABLE_SNAPSHOT_BYTES + 1,
            |image| image.snapshot_device = 0,
            |image| image.snapshot_inode = 0,
            |image| image.snapshot_size += 1,
            |image| {
                image.snapshot_device = image.source_device;
                image.snapshot_inode = image.source_inode;
            },
            |image| image.source_sha256 = [0; 32],
            |image| image.snapshot_sha256[0] ^= 1,
            |image| image.snapshot_seals = 0,
        ] {
            let mut invalid = baseline.clone();
            mutate(&mut invalid.executable_pairs.forward.daemon);
            assert!(matches!(
                validate_manifest(&invalid),
                Err(ManifestError::InvalidExecutables)
            ));
        }

        let mut aliased_pair = baseline.clone();
        aliased_pair.executable_pairs.forward.client.snapshot_device =
            aliased_pair.executable_pairs.forward.daemon.snapshot_device;
        aliased_pair.executable_pairs.forward.client.snapshot_inode =
            aliased_pair.executable_pairs.forward.daemon.snapshot_inode;
        assert!(matches!(
            validate_manifest(&aliased_pair),
            Err(ManifestError::InvalidExecutables)
        ));

        let mut wrong_generation = baseline;
        wrong_generation.executable_pairs.forward.generation = wrong_generation.source_generation;
        assert!(matches!(
            validate_manifest(&wrong_generation),
            Err(ManifestError::InvalidExecutables)
        ));
    }

    #[test]
    fn rejects_every_shared_forward_rollback_pair_mutation() {
        let (forward, rollback) = pair();
        for mutate in [
            (|manifest: &mut HandoffManifestV1| {
                manifest.handoff_id = HandoffId::new([8; 16]).unwrap();
            }) as fn(&mut HandoffManifestV1),
            |manifest| manifest.topology_revision += 1,
            |manifest| manifest.durable_state_generation += 1,
            |manifest| {
                // Each manifest still steps one generation; the pair does not.
                manifest.source_daemon_generation += 1;
                manifest.target_daemon_generation += 1;
            },
            |manifest| manifest.private_protocol += 1,
            |manifest| manifest.handoff_protocol += 1,
            |manifest| manifest.terminal_checkpoint_schema += 1,
            |manifest| manifest.splints[0].terminal_revision += 1,
            |manifest| manifest.descriptors[0].inherited_fd += 100,
            |manifest| manifest.install_prefix = PathBuf::from("/opt/splinterm/bin"),
            |manifest| {
                manifest.executable_pairs.forward.daemon.source_sha256[0] ^= 1;
                manifest.executable_pairs.forward.daemon.snapshot_sha256[0] ^= 1;
            },
        ] {
            let mut mismatched = rollback.clone();
            mutate(&mut mismatched);
            assert!(matches!(
                validate_manifest_pair(&forward, &mismatched),
                Err(ManifestError::PairMismatch)
            ));
        }
    }

    #[test]
    fn rejects_duplicate_missing_and_standard_descriptors() {
        let baseline = manifest(ManifestKind::Forward);
        let mut duplicate_slot = baseline.clone();
        duplicate_slot.descriptors.push(ManifestDescriptor {
            slot: HandoffDescriptorSlot::Listener,
            inherited_fd: 100,
        });
        assert!(matches!(
            validate_manifest(&duplicate_slot),
            Err(ManifestError::InvalidDescriptors)
        ));
        let mut duplicate_fd = baseline.clone();
        duplicate_fd.descriptors[1].inherited_fd = duplicate_fd.descriptors[0].inherited_fd;
        assert!(matches!(
            validate_manifest(&duplicate_fd),
            Err(ManifestError::InvalidDescriptors)
        ));
        let mut missing = baseline.clone();
        missing
            .descriptors
            .retain(|entry| entry.slot != HandoffDescriptorSlot::RollbackClient);
        assert!(matches!(
            validate_manifest(&missing),
            Err(ManifestError::InvalidDescriptors)
        ));
        let mut standard = baseline.clone();
        standard.descriptors[0].inherited_fd = 2;
        assert!(matches!(
            validate_manifest(&standard),
            Err(ManifestError::InvalidDescriptors)
        ));
        let mut oversized = baseline.clone();
        oversized.descriptors[0].inherited_fd = MAX_INHERITED_FD + 1;
        assert!(matches!(
            validate_manifest(&oversized),
            Err(ManifestError::InvalidDescriptors)
        ));
        for slot in [
            HandoffDescriptorSlot::Listener,
            HandoffDescriptorSlot::ImageListener,
            HandoffDescriptorSlot::CheckpointManifest,
            HandoffDescriptorSlot::RollbackManifest,
            HandoffDescriptorSlot::ForwardClient,
            HandoffDescriptorSlot::RollbackDaemon,
            HandoffDescriptorSlot::RollbackClient,
        ] {
            let mut missing = baseline.clone();
            missing.descriptors.retain(|entry| entry.slot != slot);
            assert!(matches!(
                validate_manifest(&missing),
                Err(ManifestError::InvalidDescriptors)
            ));
        }
        for slot in [
            HandoffDescriptorSlot::PtyMaster(99),
            HandoffDescriptorSlot::TerminalCheckpoint(99),
            HandoffDescriptorSlot::ImageState(99),
            HandoffDescriptorSlot::ClientProcess(0),
            HandoffDescriptorSlot::Continuation(0),
        ] {
            let mut unexpected = baseline.clone();
            unexpected.descriptors.push(ManifestDescriptor {
                slot,
                inherited_fd: 200,
            });
            assert!(matches!(
                validate_manifest(&unexpected),
                Err(ManifestError::InvalidDescriptors)
            ));
        }
    }

    type Mutation = fn(&mut HandoffManifestV1);

    fn excluded(child_pid: u32) -> ManifestExcludedSplint {
        ManifestExcludedSplint {
            lair_id: LairId::new(),
            dojo_id: DojoId::new(),
            workload_dojo_id: None,
            splint_id: SplintId::new(),
            incarnation: 2,
            child_pid,
            exit: Some(ManifestProcessExit {
                code: Some(3),
                signal: None,
            }),
        }
    }

    /// Excluded Splints round-trip canonically, share the carried Splints'
    /// identity and PID namespaces, and must match across the pair.
    #[test]
    fn excluded_splints_are_validated_and_paired() {
        let (mut forward, mut rollback) = pair();
        let first = excluded(900);
        let mut second = excluded(901);
        second.exit = None;
        forward.excluded_splints = vec![second, first];
        rollback.excluded_splints = vec![first, second];
        validate_manifest_pair(&forward, &rollback).unwrap();
        let encoded = encode_manifest(&forward).unwrap();
        let decoded = decode_manifest(&encoded).unwrap();
        assert_eq!(decoded.excluded_splints.len(), 2);
        // An empty list is omitted, so v1 encodings without one are unchanged.
        assert!(
            !String::from_utf8(encode_manifest(&manifest(ManifestKind::Forward)).unwrap())
                .unwrap()
                .contains("excluded_splints")
        );

        let invalid_cases: [(Mutation, ManifestError); 7] = [
            // Overlaps a carried Splint's identity.
            (
                |manifest| manifest.excluded_splints[0].splint_id = manifest.splints[0].splint_id,
                ManifestError::InvalidTopology,
            ),
            // Shares a carried Splint's child.
            (
                |manifest| {
                    manifest.excluded_splints[0].child_pid = manifest.splints[0].pty.child_pid;
                },
                ManifestError::InvalidTopology,
            ),
            // Duplicates another excluded record.
            (
                |manifest| manifest.excluded_splints[1] = manifest.excluded_splints[0],
                ManifestError::InvalidTopology,
            ),
            // Puts a carried Dojo in another Lair.
            (
                |manifest| manifest.excluded_splints[0].dojo_id = manifest.splints[0].dojo_id,
                ManifestError::InvalidTopology,
            ),
            (
                |manifest| manifest.excluded_splints[0].incarnation = 0,
                ManifestError::InvalidRuntime,
            ),
            (
                |manifest| manifest.excluded_splints[0].child_pid = 0,
                ManifestError::InvalidRuntime,
            ),
            (
                |manifest| {
                    manifest.excluded_splints[0].exit = Some(ManifestProcessExit {
                        code: Some(1),
                        signal: Some(9),
                    });
                },
                ManifestError::InvalidRuntime,
            ),
        ];
        for (mutate, expected) in invalid_cases {
            let mut invalid = forward.clone();
            mutate(&mut invalid);
            assert_eq!(
                std::mem::discriminant(&validate_manifest(&invalid).unwrap_err()),
                std::mem::discriminant(&expected)
            );
        }
        // Carried and excluded records together stay within the Splint bound.
        let mut crowded = with_splint_count(MAX_MANIFEST_SPLINTS);
        crowded.excluded_splints =
            vec![excluded(u32::try_from(MAX_MANIFEST_SPLINTS).unwrap() + 900)];
        assert!(matches!(
            validate_manifest(&crowded),
            Err(ManifestError::InvalidBounds)
        ));
        let mut mismatched = rollback.clone();
        mismatched.excluded_splints.pop();
        assert!(matches!(
            validate_manifest_pair(&forward, &mismatched),
            Err(ManifestError::PairMismatch)
        ));
    }

    #[test]
    fn rejects_duplicate_topology_slots_and_unsupported_runtime_state() {
        let baseline = manifest(ManifestKind::Forward);
        let mut duplicate = baseline.clone();
        duplicate.splints.push(duplicate.splints[0].clone());
        assert!(matches!(
            validate_manifest(&duplicate),
            Err(ManifestError::InvalidTopology)
        ));
        let mut duplicate_pty = baseline.clone();
        let mut second = duplicate_pty.splints[0].clone();
        second.splint_id = SplintId::new();
        // A distinct child, so the shared PTY slot is what is refused.
        second.pty.child_pid += 1;
        second.pty.process_group = second.pty.child_pid;
        second.pty.session_id = second.pty.child_pid;
        duplicate_pty.splints.push(second);
        assert!(matches!(
            validate_manifest(&duplicate_pty),
            Err(ManifestError::InvalidDescriptors)
        ));
        let mut duplicate_child = with_splint_count(2);
        let shared = duplicate_child.splints[0].pty;
        let second = &mut duplicate_child.splints[1].pty;
        second.child_pid = shared.child_pid;
        second.process_group = shared.process_group;
        second.session_id = shared.session_id;
        assert!(matches!(
            validate_manifest(&duplicate_child),
            Err(ManifestError::InvalidTopology)
        ));
        let mut conflicting_parent = with_splint_count(2);
        conflicting_parent.splints[1].dojo_id = conflicting_parent.splints[0].dojo_id;
        conflicting_parent.splints[1].lair_id = LairId::new();
        assert!(matches!(
            validate_manifest(&conflicting_parent),
            Err(ManifestError::InvalidTopology)
        ));
        let mut duplicate_image = with_splint_count(2);
        duplicate_image.descriptors.push(ManifestDescriptor {
            slot: HandoffDescriptorSlot::ImageState(0),
            inherited_fd: 3000,
        });
        for splint in &mut duplicate_image.splints {
            splint.image_state = BodyDisposition::Descriptor(0);
        }
        assert!(matches!(
            validate_manifest(&duplicate_image),
            Err(ManifestError::InvalidDescriptors)
        ));
        for mutate in [
            (|splint: &mut ManifestSplint| splint.incarnation = 0) as fn(&mut ManifestSplint),
            |splint| splint.pty.child_pid = 0,
            |splint| splint.pty.process_group += 1,
            |splint| splint.pty.session_id += 1,
            |splint| splint.size.columns = 0,
            |splint| splint.size.rows = 0,
            |splint| splint.history_generation = 0,
            |splint| splint.foreground_process_group = Some(0),
            |splint| splint.exit = ExitDisposition::Exited,
            |splint| splint.terminal_checkpoint = BodyDisposition::NotPresent,
            |splint| splint.terminal_checkpoint = BodyDisposition::Unsupported,
            |splint| splint.image_state = BodyDisposition::Unsupported,
        ] {
            let mut invalid = baseline.clone();
            mutate(&mut invalid.splints[0]);
            assert!(validate_manifest(&invalid).is_err());
        }
    }

    #[test]
    fn pty_identifiers_are_bounded_to_the_linux_pid_range() {
        let set_pty = |manifest: &mut HandoffManifestV1, pid: u32| {
            let pty = &mut manifest.splints[0].pty;
            pty.child_pid = pid;
            pty.process_group = pid;
            pty.session_id = pid;
        };
        let largest = u32::try_from(i32::MAX).unwrap();
        let mut accepted = manifest(ManifestKind::Forward);
        set_pty(&mut accepted, largest);
        accepted.splints[0].foreground_process_group = Some(largest);
        validate_manifest(&accepted).unwrap();
        // Every accepted identity must also reconstruct as a live PTY identity.
        splinterm_pty::LinuxPtyIdentity::from_raw(largest, largest, largest).unwrap();

        for pid in [largest + 1, u32::MAX] {
            assert!(splinterm_pty::LinuxPtyIdentity::from_raw(pid, pid, pid).is_err());
            let mut invalid = manifest(ManifestKind::Forward);
            set_pty(&mut invalid, pid);
            assert!(matches!(
                validate_manifest(&invalid),
                Err(ManifestError::InvalidRuntime)
            ));
            let mut invalid_foreground = manifest(ManifestKind::Forward);
            invalid_foreground.splints[0].foreground_process_group = Some(pid);
            assert!(matches!(
                validate_manifest(&invalid_foreground),
                Err(ManifestError::InvalidRuntime)
            ));
        }
    }

    /// `[value; count]` as canonical JSON.
    fn json_bytes(value: u8, count: usize) -> String {
        format!("[{}]", vec![value.to_string(); count].join(","))
    }

    /// The canonical encoding of a fixed manifest with no Windows, written
    /// out field by field as manifest v1 encoded it before the Window
    /// amendment.
    fn pre_window_golden() -> String {
        let generation = |identity: u8, patch: u8| {
            format!(
                r#"{{"build_identity":{},"build_version":{{"major":0,"minor":2,"patch":{patch}}}}}"#,
                json_bytes(identity, 32)
            )
        };
        let image = |byte: u8| {
            let sha = json_bytes(byte, 32);
            let (source_inode, snapshot_device, snapshot_inode) = (
                u16::from(byte) + 10,
                u16::from(byte) + 20,
                u16::from(byte) + 30,
            );
            // 0o100755, and the four required seals.
            format!(
                concat!(
                    r#"{{"source_device":{byte},"source_inode":{source_inode},"#,
                    r#""source_owner_uid":0,"source_mode":33261,"source_size":1024,"#,
                    r#""source_sha256":{sha},"snapshot_device":{snapshot_device},"#,
                    r#""snapshot_inode":{snapshot_inode},"snapshot_size":1024,"#,
                    r#""snapshot_sha256":{sha},"snapshot_seals":15}}"#
                ),
                byte = byte,
                source_inode = source_inode,
                snapshot_device = snapshot_device,
                snapshot_inode = snapshot_inode,
                sha = sha,
            )
        };
        let descriptors = [
            r#"{"role":"pty_master","index":0}"#,
            r#"{"role":"listener"}"#,
            r#"{"role":"image_listener"}"#,
            r#"{"role":"checkpoint_manifest"}"#,
            r#"{"role":"rollback_manifest"}"#,
            r#"{"role":"terminal_checkpoint","index":0}"#,
            r#"{"role":"forward_client"}"#,
            r#"{"role":"rollback_daemon"}"#,
            r#"{"role":"rollback_client"}"#,
        ]
        .iter()
        .zip(20..)
        .map(|(slot, fd)| format!(r#"{{"slot":{slot},"inherited_fd":{fd}}}"#))
        .collect::<Vec<_>>()
        .join(",");
        [
            r#"{"schema":1,"kind":"forward","handoff_id":"#.to_owned(),
            json_bytes(9, 16),
            r#","source_generation":"#.to_owned(),
            generation(1, 1),
            r#","target_generation":"#.to_owned(),
            generation(2, 2),
            concat!(
                r#","source_daemon_generation":1,"target_daemon_generation":2,"#,
                r#""topology_revision":4,"durable_state_generation":4,"private_protocol":1,"#,
                r#""handoff_protocol":1,"terminal_checkpoint_schema":1,"#,
                r#""descriptor_manifest_schema":1,"install_prefix":"/usr/bin","#,
                r#""executable_pairs":{"forward":{"daemon":"#
            )
            .to_owned(),
            image(2),
            r#","client":"#.to_owned(),
            image(3),
            r#","generation":"#.to_owned(),
            generation(2, 2),
            r#"},"rollback":{"daemon":"#.to_owned(),
            image(4),
            r#","client":"#.to_owned(),
            image(5),
            r#","generation":"#.to_owned(),
            generation(1, 1),
            concat!(
                r#"}},"counterpart_manifest_slot":{"role":"rollback_manifest"},"#,
                r#""splints":[{"lair_id":"11111111-1111-4111-8111-111111111111","#,
                r#""dojo_id":"22222222-2222-4222-8222-222222222222","#,
                r#""splint_id":"33333333-3333-4333-8333-333333333333","incarnation":1,"#,
                r#""pty":{"child_pid":42,"process_group":42,"session_id":42,"master_slot":0},"#,
                r#""size":{"columns":80,"rows":24,"pixel_width":800,"pixel_height":480},"#,
                r#""foreground_process_group":42,"terminal_revision":7,"history_generation":3,"#,
                r#""exit":"running","terminal_checkpoint":{"disposition":"descriptor","slot":0},"#,
                r#""image_state":{"disposition":"not_present"},"controller":"released","#,
                r#""subscriptions":"dropped"}],"descriptors":["#
            )
            .to_owned(),
            descriptors,
            "]}".to_owned(),
        ]
        .concat()
    }

    #[test]
    fn a_manifest_without_windows_encodes_byte_for_byte_as_before_the_amendment() {
        let golden = pre_window_golden();
        // Decoding accepts only bytes that re-encode identically, so the
        // amended schema still produces exactly the pre-amendment encoding.
        let decoded = decode_manifest(golden.as_bytes()).unwrap();
        assert!(decoded.windows.is_empty());
        assert_eq!(
            decoded.splints[0].controller,
            ControllerDisposition::Released
        );
        assert_eq!(encode_manifest(&decoded).unwrap(), golden.as_bytes());
        assert!(!golden.contains("windows"));

        // The same manifest with a Window adds only its record, before the
        // descriptors.
        let mut windowed = decoded;
        windowed.windows = vec![manifest_window(0, 700, &[5])];
        push_window_slots(&mut windowed, 0);
        let encoded = String::from_utf8(encode_manifest(&windowed).unwrap()).unwrap();
        assert!(encoded.contains(concat!(
            r#""subscriptions":"dropped"}],"windows":[{"index":0,"pid":700,"#,
            r#""start_time":7000,"client_device":3,"client_inode":4,"#,
            r#""old_connections":[5]}],"descriptors":["#
        )));
    }

    fn manifest_window(index: u8, pid: u32, connections: &[u64]) -> ManifestWindow {
        ManifestWindow {
            index,
            pid,
            start_time: u64::from(pid) * 10,
            client_device: 3,
            client_inode: 4,
            old_connections: connections.to_vec(),
        }
    }

    /// Adds Window `index`'s pidfd and continuation descriptor slots.
    fn push_window_slots(manifest: &mut HandoffManifestV1, index: u8) {
        for (offset, slot) in [
            HandoffDescriptorSlot::ClientProcess(index),
            HandoffDescriptorSlot::Continuation(index),
        ]
        .into_iter()
        .enumerate()
        {
            manifest.descriptors.push(ManifestDescriptor {
                slot,
                inherited_fd: 5000 + u32::from(index) * 2 + u32::try_from(offset).unwrap(),
            });
        }
    }

    /// A manifest pair whose two Windows own their slots, with the Splint's
    /// controller held by the second Window.
    fn windowed_pair() -> (HandoffManifestV1, HandoffManifestV1) {
        let (mut forward, mut rollback) = pair();
        for manifest in [&mut forward, &mut rollback] {
            manifest.windows = vec![
                manifest_window(1, 701, &[12, 11]),
                manifest_window(0, 700, &[10]),
            ];
            push_window_slots(manifest, 0);
            push_window_slots(manifest, 1);
            manifest.splints[0].controller = ControllerDisposition::HeldBy {
                window: 1,
                connection: 12,
            };
        }
        (forward, rollback)
    }

    #[test]
    fn windows_round_trip_canonically_own_their_slots_and_match_across_the_pair() {
        let (forward, mut rollback) = windowed_pair();
        validate_manifest_pair(&forward, &rollback).unwrap();
        let encoded = encode_manifest(&forward).unwrap();
        let decoded = decode_manifest(&encoded).unwrap();
        // Canonical order: by index, each Window's connections ascending.
        assert_eq!(
            decoded.windows,
            vec![
                manifest_window(0, 700, &[10]),
                manifest_window(1, 701, &[11, 12])
            ]
        );
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.contains(r#""controller":{"held_by":{"window":1,"connection":12}}"#));
        assert!(
            text.contains(r#"{"slot":{"role":"client_process","index":1},"inherited_fd":5002}"#)
        );
        assert!(text.contains(r#"{"slot":{"role":"continuation","index":0},"inherited_fd":5001}"#));

        // Order alone never breaks the pair; a different Window set does.
        rollback.windows.reverse();
        rollback.windows[1].old_connections.reverse();
        validate_manifest_pair(&forward, &rollback).unwrap();
        for mutate in [
            (|manifest: &mut HandoffManifestV1| manifest.windows[0].start_time += 1)
                as fn(&mut HandoffManifestV1),
            |manifest| manifest.windows[0].client_inode += 1,
            |manifest| manifest.windows[0].pid += 10,
            |manifest| manifest.windows[1].old_connections.push(13),
            |manifest| {
                manifest.windows.retain(|window| window.index == 0);
                manifest.descriptors.retain(|entry| {
                    !matches!(
                        entry.slot,
                        HandoffDescriptorSlot::ClientProcess(1)
                            | HandoffDescriptorSlot::Continuation(1)
                    )
                });
                manifest.splints[0].controller = ControllerDisposition::Released;
            },
        ] {
            let mut mismatched = rollback.clone();
            mutate(&mut mismatched);
            validate_manifest(&mismatched).unwrap();
            assert!(matches!(
                validate_manifest_pair(&forward, &mismatched),
                Err(ManifestError::PairMismatch)
            ));
        }
        // Splint records, held controllers included, match exactly too.
        let mut released = rollback.clone();
        released.splints[0].controller = ControllerDisposition::Released;
        assert!(matches!(
            validate_manifest_pair(&forward, &released),
            Err(ManifestError::PairMismatch)
        ));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "every Window record and held-controller invariant is reviewed together"
    )]
    fn rejects_every_malformed_window_record_slot_and_held_controller() {
        let (baseline, _) = windowed_pair();
        validate_manifest(&baseline).unwrap();
        let invalid_cases: [(Mutation, ManifestError); 21] = [
            // Indices are dense from 0 and unique.
            (
                |manifest| manifest.windows[0].index = 2,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].index = 0,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].pid = 0,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].pid = u32::try_from(i32::MAX).unwrap() + 1,
                ManifestError::InvalidWindows,
            ),
            // One record per process.
            (
                |manifest| manifest.windows[0].pid = manifest.windows[1].pid,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].start_time = 0,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].client_device = 0,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].client_inode = 0,
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].old_connections.clear(),
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].old_connections.push(0),
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| manifest.windows[0].old_connections.push(11),
                ManifestError::InvalidWindows,
            ),
            // No two Windows share a connection.
            (
                |manifest| manifest.windows[0].old_connections.push(10),
                ManifestError::InvalidWindows,
            ),
            // Each Window owns exactly its two slots.
            (
                |manifest| {
                    manifest
                        .descriptors
                        .retain(|entry| entry.slot != HandoffDescriptorSlot::Continuation(1));
                },
                ManifestError::InvalidDescriptors,
            ),
            (
                |manifest| {
                    manifest
                        .descriptors
                        .retain(|entry| entry.slot != HandoffDescriptorSlot::ClientProcess(0));
                },
                ManifestError::InvalidDescriptors,
            ),
            (
                |manifest| push_window_slots(manifest, 2),
                ManifestError::InvalidDescriptors,
            ),
            // Dropping a Window leaves its slots and held controller behind.
            (
                |manifest| {
                    manifest.windows.retain(|window| window.index == 0);
                    manifest.splints[0].controller = ControllerDisposition::Released;
                },
                ManifestError::InvalidDescriptors,
            ),
            // A held controller names one of its own Window's connections.
            (
                |manifest| {
                    manifest.splints[0].controller = ControllerDisposition::HeldBy {
                        window: 2,
                        connection: 12,
                    };
                },
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| {
                    manifest.splints[0].controller = ControllerDisposition::HeldBy {
                        window: 0,
                        connection: 12,
                    };
                },
                ManifestError::InvalidWindows,
            ),
            (
                |manifest| {
                    manifest.splints[0].controller = ControllerDisposition::HeldBy {
                        window: 1,
                        connection: 99,
                    };
                },
                ManifestError::InvalidWindows,
            ),
            // Bounds.
            (
                |manifest| {
                    manifest.windows = (0..=MAX_MANIFEST_WINDOWS)
                        .map(|index| {
                            manifest_window(
                                u8::try_from(index).unwrap(),
                                u32::try_from(index).unwrap() + 700,
                                &[u64::try_from(index).unwrap() + 1],
                            )
                        })
                        .collect();
                },
                ManifestError::InvalidBounds,
            ),
            (
                |manifest| {
                    manifest.windows[0].old_connections =
                        (1..=u64::try_from(MAX_MANIFEST_WINDOW_CONNECTIONS).unwrap()).collect();
                },
                ManifestError::InvalidBounds,
            ),
        ];
        for (mutate, expected) in invalid_cases {
            let mut invalid = baseline.clone();
            mutate(&mut invalid);
            assert_eq!(
                std::mem::discriminant(&validate_manifest(&invalid).unwrap_err()),
                std::mem::discriminant(&expected)
            );
        }

        // A held controller needs a Window at all.
        let mut unheld = manifest(ManifestKind::Forward);
        unheld.splints[0].controller = ControllerDisposition::HeldBy {
            window: 0,
            connection: 1,
        };
        assert!(matches!(
            validate_manifest(&unheld),
            Err(ManifestError::InvalidWindows)
        ));
        // Unknown fields in a held controller never decode.
        let text = String::from_utf8(encode_manifest(&baseline).unwrap())
            .unwrap()
            .replacen(r#""connection":12}"#, r#""connection":12,"extra":1}"#, 1);
        assert!(matches!(
            decode_manifest(text.as_bytes()),
            Err(ManifestError::Encoding(_))
        ));
    }

    #[test]
    fn maximum_windows_fit_beside_the_maximum_splints() {
        let mut maximum = with_splint_count(MAX_MANIFEST_SPLINTS);
        let per_window = MAX_MANIFEST_WINDOW_CONNECTIONS / MAX_MANIFEST_WINDOWS;
        let mut next_connection = u64::MAX;
        for index in 0..MAX_MANIFEST_WINDOWS {
            let index = u8::try_from(index).unwrap();
            // The widest values each field can hold.
            let window = ManifestWindow {
                index,
                pid: u32::try_from(i32::MAX).unwrap() - u32::from(index),
                start_time: u64::MAX,
                client_device: u64::MAX,
                client_inode: u64::MAX,
                old_connections: (0..per_window)
                    .map(|_| {
                        next_connection -= 1;
                        next_connection
                    })
                    .collect(),
            };
            push_window_slots(&mut maximum, index);
            maximum.windows.push(window);
        }
        // Each connection holds at most one controller, so at most
        // `MAX_MANIFEST_WINDOW_CONNECTIONS` Splints are held; the rest are
        // released.
        let held = maximum.windows.iter().flat_map(|window| {
            window
                .old_connections
                .iter()
                .map(|&connection| (window.index, connection))
        });
        for (splint, (window, connection)) in maximum.splints.iter_mut().zip(held) {
            splint.controller = ControllerDisposition::HeldBy { window, connection };
        }
        let mut shared = maximum.clone();
        shared.splints[1].controller = shared.splints[0].controller;
        assert!(matches!(
            encode_manifest(&shared),
            Err(ManifestError::InvalidWindows)
        ));
        let bytes = encode_manifest(&maximum).unwrap();
        println!(
            "maximum manifest with {MAX_MANIFEST_SPLINTS} Splints and {MAX_MANIFEST_WINDOWS} \
             Windows: {} of {MAX_HANDOFF_MANIFEST_BYTES} bytes",
            bytes.len()
        );
        assert!(bytes.len() < MAX_HANDOFF_MANIFEST_BYTES);
        let decoded = decode_manifest(&bytes).unwrap();
        assert_eq!(decoded.windows.len(), MAX_MANIFEST_WINDOWS);
        assert!(decoded.descriptors.len() <= MAX_HANDOFF_DESCRIPTORS);
    }

    #[test]
    fn validate_manifest_pair_allows_distinct_nix_store_prefixes_only() {
        let (mut forward, mut rollback) = pair();
        forward.install_prefix =
            PathBuf::from("/nix/store/11111111111111111111111111111111-splinterm-0.4.0/bin");
        rollback.install_prefix =
            PathBuf::from("/nix/store/00000000000000000000000000000000-splinterm-0.3.0/bin");
        validate_manifest_pair(&forward, &rollback).unwrap();

        let (mut non_nix_forward, mut non_nix_rollback) = pair();
        non_nix_forward.install_prefix = PathBuf::from("/opt/splinterm/bin");
        non_nix_rollback.install_prefix = PathBuf::from("/usr/bin");
        assert!(matches!(
            validate_manifest_pair(&non_nix_forward, &non_nix_rollback),
            Err(ManifestError::PairMismatch)
        ));
    }

    pub(crate) fn minimal_manifest_for_splint(
        lair_id: LairId,
        dojo_id: DojoId,
        splint_id: SplintId,
    ) -> HandoffManifestV1 {
        let mut m = manifest(ManifestKind::Forward);
        m.splints[0].lair_id = lair_id;
        m.splints[0].dojo_id = dojo_id;
        m.splints[0].splint_id = splint_id;
        m.splints[0].incarnation = 42;
        m
    }
}
