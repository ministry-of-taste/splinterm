//! Root-trust package provenance for sealed daemon/client pairs.
//!
//! This proves local package coherence against owner-controlled metadata. It is
//! not a signature or an attestation against root compromise.
//!
//! A `nix-store` record is weaker still: any user the Nix daemon serves can
//! realise a root-owned store output with a self-consistent record claiming any
//! commit. The record binds the hashes of the binaries beside it, but the
//! commit is asserted by whoever built the output. Authority to hand off to a
//! store generation must come from how the forward path is chosen (the system
//! or user profile), never from store ownership alone.

use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    executable_snapshot::{HandoffExecutableSnapshots, SealedExecutablePair},
    handoff_compatibility::{
        BuildIdentity, BuildVersion, ExecutablePairBinding, ExecutablePairPreflight,
        HandoffCapabilities,
    },
};

/// Record location relative to the install prefix that holds `bin/splinterd`.
pub const PACKAGE_PROVENANCE_RELATIVE_PATH: &str = "share/splinterm/package-provenance-v1.json";
const DISTRIBUTION_PREFIX: &str = "/usr";
const NIX_STORE: &str = "/nix/store";
pub const MAX_PACKAGE_PROVENANCE_BYTES: usize = 4096;
const MAX_PACKAGE_PROVENANCE_BYTES_U64: u64 = 4096;
const PACKAGE_NAME: &str = "splinterm";
const PACKAGE_ARCHITECTURE: &str = std::env::consts::ARCH;
const ZERO_COMMIT: &str = "0000000000000000000000000000000000000000";
const MAX_PATH_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildProvenanceKind {
    Unpackaged,
    LocalCommittedHead,
    ReleaseCandidate,
    NixStore,
}

impl BuildProvenanceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unpackaged => "unpackaged",
            Self::LocalCommittedHead => "local-committed-head",
            Self::ReleaseCandidate => "release-candidate",
            Self::NixStore => "nix-store",
        }
    }

    fn parse(value: &str) -> Result<Self, PackageProvenanceError> {
        match value {
            "local-committed-head" => Ok(Self::LocalCommittedHead),
            "release-candidate" => Ok(Self::ReleaseCandidate),
            "nix-store" => Ok(Self::NixStore),
            "unpackaged" => Ok(Self::Unpackaged),
            _ => Err(PackageProvenanceError::InvalidRecord),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompiledBuildProvenance {
    pub source_commit: &'static str,
    pub kind: BuildProvenanceKind,
    pub build_version: &'static str,
    pub pair_build_identity: BuildIdentity,
}

/// The build salt a package record may name (Plan 0061 D9).
///
/// Only an `integration-test` build has one: it carries
/// [`crate::integration_test_seams::BUILD_SALT_BYTES`] bytes, all zero when
/// the record names none. Every other build has no salt at all (the type is
/// `()`), its record wire format has no salt field, and a record naming one
/// is refused as an unknown field. Shipped verification therefore computes
/// exactly [`derive_pair_build_identity`].
#[cfg(feature = "integration-test")]
type RecordBuildSalt = [u8; crate::integration_test_seams::BUILD_SALT_BYTES];
#[cfg(not(feature = "integration-test"))]
type RecordBuildSalt = ();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageProvenanceRecord {
    source_path: PathBuf,
    source_commit: String,
    kind: BuildProvenanceKind,
    build_version: String,
    pair_build_identity: BuildIdentity,
    daemon_sha256: [u8; 32],
    client_sha256: [u8; 32],
    build_salt: RecordBuildSalt,
}

impl PackageProvenanceRecord {
    pub(crate) const fn executable_digests(&self) -> ([u8; 32], [u8; 32]) {
        (self.daemon_sha256, self.client_sha256)
    }

    /// Opens and parses one bounded root-trust package record without following
    /// symlinks in any path component.
    ///
    /// Only Nix store locations are checked here. Callers must pass the path
    /// from [`package_provenance_path`]; any other root-owned file outside the
    /// store would otherwise be accepted as a distribution record.
    ///
    /// # Errors
    ///
    /// Rejects unsafe paths, missing or malformed records, incorrect ownership
    /// or mode, non-regular files, and oversized content.
    pub fn load(path: &Path, expected_owner_uid: u32) -> Result<Self, PackageProvenanceError> {
        validate_path(path)?;
        let descriptor = openat2(
            CWD,
            path,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map_err(errno_io)
        .map_err(|source| PackageProvenanceError::Open {
            path: path.to_path_buf(),
            source,
        })?;
        let mut file = File::from(descriptor);
        let metadata = file.metadata().map_err(PackageProvenanceError::Inspect)?;
        validate_metadata(&metadata, expected_owner_uid)?;
        let expected_size =
            usize::try_from(metadata.len()).map_err(|_| PackageProvenanceError::InvalidMetadata)?;
        let mut bytes = Vec::with_capacity(expected_size);
        file.by_ref()
            .take(MAX_PACKAGE_PROVENANCE_BYTES_U64 + 1)
            .read_to_end(&mut bytes)
            .map_err(PackageProvenanceError::Read)?;
        if bytes.len() != expected_size || bytes.len() > MAX_PACKAGE_PROVENANCE_BYTES {
            return Err(PackageProvenanceError::InvalidMetadata);
        }
        let wire: PackageProvenanceWire =
            serde_json::from_slice(&bytes).map_err(PackageProvenanceError::Parse)?;
        Self::from_wire(path, wire)
    }

    fn from_wire(
        source_path: &Path,
        wire: PackageProvenanceWire,
    ) -> Result<Self, PackageProvenanceError> {
        if wire.schema != 1
            || wire.package != PACKAGE_NAME
            || wire.architecture != PACKAGE_ARCHITECTURE
            || !valid_commit(&wire.source_commit)
            || !valid_version(&wire.build_version)
        {
            return Err(PackageProvenanceError::InvalidRecord);
        }
        parse_build_version(&wire.build_version)?;
        let kind = BuildProvenanceKind::parse(&wire.provenance)?;
        if kind == BuildProvenanceKind::Unpackaged || wire.source_commit == ZERO_COMMIT {
            return Err(PackageProvenanceError::Unpackaged);
        }
        // A Nix record is trusted only inside a store output, and only a Nix
        // record may come from one.
        let in_store = source_path.starts_with(NIX_STORE);
        if in_store != (kind == BuildProvenanceKind::NixStore)
            || (in_store && !is_store_output_record(source_path))
        {
            return Err(PackageProvenanceError::LocationMismatch);
        }
        #[cfg(feature = "integration-test")]
        let build_salt = parse_record_build_salt(wire.integration_test_build_salt.as_deref())?;
        #[cfg(not(feature = "integration-test"))]
        let build_salt = ();
        Ok(Self {
            source_path: source_path.to_path_buf(),
            source_commit: wire.source_commit,
            kind,
            build_version: wire.build_version,
            pair_build_identity: BuildIdentity::new(parse_hex(&wire.pair_build_identity)?)
                .map_err(|_| PackageProvenanceError::InvalidRecord)?,
            daemon_sha256: parse_hex(&wire.daemon_sha256)?,
            client_sha256: parse_hex(&wire.client_sha256)?,
            build_salt,
        })
    }

    /// Binds this package record to one exact materialized pair and its
    /// authenticated preflight report.
    ///
    /// # Errors
    ///
    /// Rejects executable hash, version, capability-derived build identity, or
    /// preflight identity mismatches.
    pub fn verify_pair(
        &self,
        pair: &SealedExecutablePair,
        preflight: ExecutablePairPreflight,
    ) -> Result<ValidatedPackageProvenance, PackageProvenanceError> {
        if preflight.snapshots != ExecutablePairBinding::from_snapshots(pair) {
            return Err(PackageProvenanceError::BuildMismatch);
        }
        if pair.daemon().source().sha256 != self.daemon_sha256
            || pair.client().source().sha256 != self.client_sha256
        {
            return Err(PackageProvenanceError::ExecutableMismatch);
        }
        let expected_version = parse_build_version(&self.build_version)?;
        if preflight.pair_build_version != expected_version {
            return Err(PackageProvenanceError::BuildMismatch);
        }
        let derived = recorded_pair_build_identity(
            &self.source_commit,
            self.kind,
            &self.build_version,
            preflight.capabilities,
            self.build_salt,
        )?;
        if derived != self.pair_build_identity
            || preflight.pair_build_identity != self.pair_build_identity
        {
            return Err(PackageProvenanceError::BuildMismatch);
        }
        Ok(ValidatedPackageProvenance {
            source_path: self.source_path.clone(),
            source_commit: self.source_commit.clone(),
            kind: self.kind,
            build_version: self.build_version.clone(),
            pair_build_identity: self.pair_build_identity,
            daemon_sha256: self.daemon_sha256,
            client_sha256: self.client_sha256,
            snapshots: preflight.snapshots,
            build_salt: self.build_salt,
        })
    }
}

/// Locates the package record installed with one daemon executable.
///
/// Distribution packages keep the record under `/usr`; Nix keeps each
/// generation's record inside that generation's own store output.
///
/// # Errors
///
/// Rejects a daemon outside `/usr/bin` or a direct `/nix/store/<output>/bin`.
pub fn package_provenance_path(daemon: &Path) -> Result<PathBuf, PackageProvenanceError> {
    validate_path(daemon)?;
    let prefix = daemon
        .parent()
        .filter(|bin| bin.file_name() == Some(OsStr::new("bin")))
        .and_then(Path::parent)
        .ok_or(PackageProvenanceError::InvalidPath)?;
    let packaged_prefix =
        prefix == Path::new(DISTRIBUTION_PREFIX) || prefix.parent() == Some(Path::new(NIX_STORE));
    if daemon.file_name() != Some(OsStr::new("splinterd")) || !packaged_prefix {
        return Err(PackageProvenanceError::InvalidPath);
    }
    Ok(prefix.join(PACKAGE_PROVENANCE_RELATIVE_PATH))
}

/// Whether `path` is a direct Nix store output's `bin` directory
/// (`/nix/store/<output>/bin`), in canonical absolute form.
#[must_use]
pub fn is_nix_store_bin_prefix(path: &Path) -> bool {
    validate_path(path).is_ok()
        && path.file_name() == Some(OsStr::new("bin"))
        && path
            .parent()
            .and_then(Path::parent)
            .is_some_and(|store| store == Path::new(NIX_STORE))
}

/// Whether a path is exactly the record of one direct store output, the only
/// location [`package_provenance_path`] yields inside the store.
fn is_store_output_record(path: &Path) -> bool {
    path.strip_prefix(NIX_STORE)
        .ok()
        .and_then(|rest| rest.components().next())
        .is_some_and(|output| {
            Path::new(NIX_STORE)
                .join(output)
                .join(PACKAGE_PROVENANCE_RELATIVE_PATH)
                == path
        })
}

/// Validates both package generations atomically against their exact sealed
/// sources and authenticated reports.
///
/// # Errors
///
/// Returns an error without a partial result when either generation fails.
pub fn validate_handoff_package_provenance(
    forward_record: &PackageProvenanceRecord,
    rollback_record: &PackageProvenanceRecord,
    snapshots: &HandoffExecutableSnapshots,
    forward_preflight: ExecutablePairPreflight,
    rollback_preflight: ExecutablePairPreflight,
) -> Result<ValidatedHandoffPackageProvenance, PackageProvenanceError> {
    let forward = forward_record.verify_pair(snapshots.forward(), forward_preflight)?;
    let rollback = rollback_record.verify_pair(snapshots.rollback(), rollback_preflight)?;
    Ok(ValidatedHandoffPackageProvenance { forward, rollback })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedHandoffPackageProvenance {
    forward: ValidatedPackageProvenance,
    rollback: ValidatedPackageProvenance,
}

impl ValidatedHandoffPackageProvenance {
    /// Pairs the forward generation's validated package record with the
    /// rollback generation's. Each was bound to its sealed pair and
    /// authenticated report when it was verified, and [`Self::validate_against`]
    /// rebinds both before the pair is accepted as handoff authority.
    pub(crate) fn from_generations(
        forward: ValidatedPackageProvenance,
        rollback: ValidatedPackageProvenance,
    ) -> Self {
        Self { forward, rollback }
    }

    /// Rebinds this opaque package-validation result to the exact snapshots and
    /// authenticated reports used by a later coordinator stage.
    ///
    /// # Errors
    ///
    /// Rejects pair substitution or any build identity, version, or executable
    /// digest that differs from the records validated earlier.
    pub(crate) fn validate_against(
        &self,
        snapshots: &HandoffExecutableSnapshots,
        forward_preflight: ExecutablePairPreflight,
        rollback_preflight: ExecutablePairPreflight,
    ) -> Result<(), PackageProvenanceError> {
        validate_package_binding(&self.forward, snapshots.forward(), forward_preflight)?;
        validate_package_binding(&self.rollback, snapshots.rollback(), rollback_preflight)
    }

    #[cfg(test)]
    pub(crate) fn from_verified_for_test(
        snapshots: &HandoffExecutableSnapshots,
        forward_preflight: ExecutablePairPreflight,
        rollback_preflight: ExecutablePairPreflight,
    ) -> Self {
        Self {
            forward: validated_for_test(snapshots.forward(), forward_preflight),
            rollback: validated_for_test(snapshots.rollback(), rollback_preflight),
        }
    }
}

fn validate_package_binding(
    provenance: &ValidatedPackageProvenance,
    pair: &SealedExecutablePair,
    preflight: ExecutablePairPreflight,
) -> Result<(), PackageProvenanceError> {
    if preflight.snapshots != ExecutablePairBinding::from_snapshots(pair)
        || provenance.snapshots != preflight.snapshots
        || provenance.daemon_sha256 != pair.daemon().source().sha256
        || provenance.client_sha256 != pair.client().source().sha256
        || provenance.pair_build_identity != preflight.pair_build_identity
        || parse_build_version(&provenance.build_version)? != preflight.pair_build_version
    {
        return Err(PackageProvenanceError::BuildMismatch);
    }
    // The pair identity hashes every capability range, so a later report that
    // keeps the identity but changes a range is not the report validated here.
    let derived = recorded_pair_build_identity(
        &provenance.source_commit,
        provenance.kind,
        &provenance.build_version,
        preflight.capabilities,
        provenance.build_salt,
    )?;
    if derived != provenance.pair_build_identity {
        return Err(PackageProvenanceError::BuildMismatch);
    }
    Ok(())
}

/// The pair identity a package record must carry: the canonical derivation
/// from its build metadata, salted in an `integration-test` build by the
/// record's own build salt exactly as a salted image salts its compiled
/// identity (Plan 0061 D9). Every other build has no salt, so this is
/// [`derive_pair_build_identity`] unchanged.
fn recorded_pair_build_identity(
    source_commit: &str,
    kind: BuildProvenanceKind,
    build_version: &str,
    capabilities: HandoffCapabilities,
    build_salt: RecordBuildSalt,
) -> Result<BuildIdentity, PackageProvenanceError> {
    let derived = derive_pair_build_identity(source_commit, kind, build_version, capabilities)?;
    #[cfg(feature = "integration-test")]
    let derived = crate::integration_test_seams::salted_pair_build_identity(derived, build_salt);
    #[cfg(not(feature = "integration-test"))]
    let () = build_salt;
    Ok(derived)
}

/// The identity a package record for a salted `integration-test` image must
/// carry, computed exactly as verification computes the identity it expects
/// (Plan 0061 D9). A test writes this, with the same salt in the record's
/// `integration_test_build_salt`, into the provenance record of the salted
/// pair it installs. An all-zero salt yields the unsalted derivation.
///
/// # Errors
/// Rejects malformed commit/version metadata or invalid capability ranges.
#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub fn salted_record_pair_build_identity_for_integration_test(
    source_commit: &str,
    kind: BuildProvenanceKind,
    build_version: &str,
    capabilities: HandoffCapabilities,
    build_salt: [u8; crate::integration_test_seams::BUILD_SALT_BYTES],
) -> Result<BuildIdentity, PackageProvenanceError> {
    recorded_pair_build_identity(source_commit, kind, build_version, capabilities, build_salt)
}

/// Parses a record's optional test build salt: absent is no salt (all
/// zero); present must be exactly the salt's lowercase hexadecimal bytes
/// and not all zero, so each salt has one spelling.
#[cfg(feature = "integration-test")]
fn parse_record_build_salt(value: Option<&str>) -> Result<RecordBuildSalt, PackageProvenanceError> {
    let Some(value) = value else {
        return Ok(RecordBuildSalt::default());
    };
    let salt = parse_hex(value)?;
    if salt == RecordBuildSalt::default() {
        return Err(PackageProvenanceError::InvalidRecord);
    }
    Ok(salt)
}

#[cfg(test)]
const TEST_SOURCE_COMMIT: &str = "1234567890abcdef1234567890abcdef12345678";

/// Derives the identity that
/// [`ValidatedHandoffPackageProvenance::from_verified_for_test`] binds to one
/// test preflight report.
#[cfg(test)]
pub(crate) fn test_pair_build_identity(
    version: BuildVersion,
    capabilities: HandoffCapabilities,
) -> BuildIdentity {
    derive_pair_build_identity(
        TEST_SOURCE_COMMIT,
        BuildProvenanceKind::LocalCommittedHead,
        &test_build_version(version),
        capabilities,
    )
    .expect("test build metadata is canonical")
}

#[cfg(test)]
fn test_build_version(version: BuildVersion) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

#[cfg(test)]
fn validated_for_test(
    pair: &SealedExecutablePair,
    preflight: ExecutablePairPreflight,
) -> ValidatedPackageProvenance {
    ValidatedPackageProvenance {
        source_path: PathBuf::from("/test/package-provenance-v1.json"),
        source_commit: TEST_SOURCE_COMMIT.to_owned(),
        kind: BuildProvenanceKind::LocalCommittedHead,
        build_version: test_build_version(preflight.pair_build_version),
        pair_build_identity: preflight.pair_build_identity,
        daemon_sha256: pair.daemon().source().sha256,
        client_sha256: pair.client().source().sha256,
        snapshots: preflight.snapshots,
        build_salt: RecordBuildSalt::default(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedPackageProvenance {
    pub source_path: PathBuf,
    pub source_commit: String,
    pub kind: BuildProvenanceKind,
    pub build_version: String,
    pub pair_build_identity: BuildIdentity,
    pub daemon_sha256: [u8; 32],
    pub client_sha256: [u8; 32],
    snapshots: ExecutablePairBinding,
    build_salt: RecordBuildSalt,
}

impl ValidatedPackageProvenance {
    /// Re-establishes validated provenance for a distribution rollback pair
    /// whose on-disk provenance record was overwritten in place by the forward
    /// package before the rollback occurred.
    ///
    /// Only non-Nix distribution builds (`LocalCommittedHead` / `ReleaseCandidate`)
    /// are admitted here; Nix store outputs keep an immutable provenance file in
    /// each generation's store output and must load it from disk.
    ///
    /// # Errors
    /// Rejects unpackaged or Nix-store builds, mismatched snapshots, or any
    /// mismatch against the running binary's compiled build metadata.
    pub(crate) fn from_adopted_rollback(
        source_path: PathBuf,
        pair: &SealedExecutablePair,
        preflight: ExecutablePairPreflight,
        compiled: CompiledBuildProvenance,
    ) -> Result<Self, PackageProvenanceError> {
        if !matches!(
            compiled.kind,
            BuildProvenanceKind::LocalCommittedHead | BuildProvenanceKind::ReleaseCandidate
        ) {
            return Err(PackageProvenanceError::LocationMismatch);
        }
        let expected_snapshots = ExecutablePairBinding::from_snapshots(pair);
        if preflight.snapshots != expected_snapshots
            || preflight.pair_build_identity != compiled.pair_build_identity
            || parse_build_version(compiled.build_version)? != preflight.pair_build_version
        {
            return Err(PackageProvenanceError::BuildMismatch);
        }
        #[cfg(feature = "integration-test")]
        let build_salt = crate::integration_test_seams::build_salt();
        #[cfg(not(feature = "integration-test"))]
        let build_salt = ();
        let derived = recorded_pair_build_identity(
            compiled.source_commit,
            compiled.kind,
            compiled.build_version,
            preflight.capabilities,
            build_salt,
        )?;
        if derived != compiled.pair_build_identity {
            return Err(PackageProvenanceError::BuildMismatch);
        }
        Ok(Self {
            source_path,
            source_commit: compiled.source_commit.to_owned(),
            kind: compiled.kind,
            build_version: compiled.build_version.to_owned(),
            pair_build_identity: compiled.pair_build_identity,
            daemon_sha256: pair.daemon().source().sha256,
            client_sha256: pair.client().source().sha256,
            snapshots: expected_snapshots,
            build_salt,
        })
    }
}

#[derive(Debug, Error)]
pub enum PackageProvenanceError {
    #[error("package provenance path is not a bounded canonical absolute path")]
    InvalidPath,
    #[error("cannot open package provenance {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot inspect package provenance: {0}")]
    Inspect(#[source] io::Error),
    #[error("package provenance ownership, mode, type, or size is invalid")]
    InvalidMetadata,
    #[error("cannot read package provenance: {0}")]
    Read(#[source] io::Error),
    #[error("cannot parse package provenance: {0}")]
    Parse(#[source] serde_json::Error),
    #[error("package provenance record is invalid")]
    InvalidRecord,
    #[error("unpackaged development builds cannot authorize handoff")]
    Unpackaged,
    #[error("package provenance kind does not match its install location")]
    LocationMismatch,
    #[error("package executable hashes do not match the sealed source pair")]
    ExecutableMismatch,
    #[error("package build identity does not match authenticated preflight")]
    BuildMismatch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageProvenanceWire {
    schema: u16,
    package: String,
    architecture: String,
    provenance: String,
    source_commit: String,
    build_version: String,
    pair_build_identity: String,
    daemon_sha256: String,
    client_sha256: String,
    /// The test build salt of a salted pair's record (Plan 0061 D9). Only
    /// `integration-test` builds know this field; every other build refuses
    /// a record naming it as an unknown field. An unsalted record omits it:
    /// `null` is refused, so "no salt" has one spelling.
    #[cfg(feature = "integration-test")]
    #[serde(default, deserialize_with = "deserialize_present_salt")]
    integration_test_build_salt: Option<String>,
}

/// Accepts the salt field only as a string. `#[serde(default)]` alone would
/// also read `null` as no salt; absence is the only spelling of that.
#[cfg(feature = "integration-test")]
fn deserialize_present_salt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// Returns build provenance compiled into both daemon and client through their
/// shared daemon library.
///
/// # Errors
///
/// Returns an error only if compile-time metadata violates the closed format.
pub fn compiled_build_provenance(
    capabilities: HandoffCapabilities,
) -> Result<CompiledBuildProvenance, PackageProvenanceError> {
    let source_commit = env!("SPLINTERM_BUILD_COMMIT");
    let kind = BuildProvenanceKind::parse(env!("SPLINTERM_BUILD_PROVENANCE"))?;
    let build_version = env!("CARGO_PKG_VERSION");
    if !valid_commit(source_commit)
        || !valid_version(build_version)
        || (kind == BuildProvenanceKind::Unpackaged) != (source_commit == ZERO_COMMIT)
    {
        return Err(PackageProvenanceError::InvalidRecord);
    }
    let pair_build_identity =
        derive_pair_build_identity(source_commit, kind, build_version, capabilities)?;
    // An integration-test image may carry a build salt (Plan 0061 D9), so an
    // exec test can run a forward pair whose identity differs from its own.
    #[cfg(feature = "integration-test")]
    let pair_build_identity =
        crate::integration_test_seams::salt_compiled_identity(pair_build_identity);
    Ok(CompiledBuildProvenance {
        source_commit,
        kind,
        build_version,
        pair_build_identity,
    })
}

/// Derives the canonical pair identity shared by packaging and preflight.
///
/// # Errors
///
/// Rejects malformed commit/version metadata or invalid capability ranges.
pub fn derive_pair_build_identity(
    source_commit: &str,
    kind: BuildProvenanceKind,
    build_version: &str,
    capabilities: HandoffCapabilities,
) -> Result<BuildIdentity, PackageProvenanceError> {
    if !valid_commit(source_commit) || !valid_version(build_version) {
        return Err(PackageProvenanceError::InvalidRecord);
    }
    let mut hasher = Sha256::new();
    hasher.update(b"splinterm-package-pair-v1\0");
    hasher.update(source_commit.as_bytes());
    hasher.update([0]);
    hasher.update(kind.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(build_version.as_bytes());
    for range in [
        capabilities.private_protocol,
        capabilities.handoff_protocol,
        capabilities.terminal_checkpoint,
        capabilities.descriptor_manifest,
    ] {
        hasher.update(range.minimum().to_be_bytes());
        hasher.update(range.maximum().to_be_bytes());
    }
    BuildIdentity::new(hasher.finalize().into()).map_err(|_| PackageProvenanceError::InvalidRecord)
}

fn validate_path(path: &Path) -> Result<(), PackageProvenanceError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PATH_BYTES || !path.is_absolute() {
        return Err(PackageProvenanceError::InvalidPath);
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        return Err(PackageProvenanceError::InvalidPath);
    }
    Ok(())
}

fn validate_metadata(
    metadata: &Metadata,
    expected_owner_uid: u32,
) -> Result<(), PackageProvenanceError> {
    if !metadata.is_file()
        || metadata.uid() != expected_owner_uid
        || metadata.mode() & 0o022 != 0
        || metadata.len() == 0
        || metadata.len() > MAX_PACKAGE_PROVENANCE_BYTES_U64
    {
        return Err(PackageProvenanceError::InvalidMetadata);
    }
    Ok(())
}

fn valid_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

fn parse_build_version(value: &str) -> Result<BuildVersion, PackageProvenanceError> {
    let release = value.split_once('-').map_or(value, |(release, _)| release);
    let mut parts = release.split('.');
    let major = parse_u16(parts.next())?;
    let minor = parse_u16(parts.next())?;
    let patch = parse_u16(parts.next())?;
    if parts.next().is_some() {
        return Err(PackageProvenanceError::InvalidRecord);
    }
    Ok(BuildVersion::new(major, minor, patch))
}

fn parse_u16(value: Option<&str>) -> Result<u16, PackageProvenanceError> {
    value
        .ok_or(PackageProvenanceError::InvalidRecord)?
        .parse()
        .map_err(|_| PackageProvenanceError::InvalidRecord)
}

/// Exactly `N` bytes spelled as `2 * N` lowercase hexadecimal digits.
fn parse_hex<const N: usize>(value: &str) -> Result<[u8; N], PackageProvenanceError> {
    if value.len() != 2 * N
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(PackageProvenanceError::InvalidRecord);
    }
    let mut bytes = [0_u8; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let offset = index * 2;
        *byte = u8::from_str_radix(&value[offset..offset + 2], 16)
            .map_err(|_| PackageProvenanceError::InvalidRecord)?;
    }
    Ok(bytes)
}

fn errno_io(error: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(error.raw_os_error())
}

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write as _,
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use crate::{
        executable_snapshot::{
            ExecutableSnapshotPolicy, ExecutableSourcePair, HandoffExecutableSnapshots,
            RetainedRollbackExecutables,
        },
        handoff_compatibility::{ExecutablePairBinding, VersionRange},
    };

    use super::*;

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct Fixture {
        directory: PathBuf,
        snapshots: HandoffExecutableSnapshots,
        record: PathBuf,
        capabilities: HandoffCapabilities,
        identity: BuildIdentity,
    }

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "splinterd-package-provenance-{}-{unique}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&directory).unwrap();
            let pair_directory = directory.join("pair");
            fs::create_dir(&pair_directory).unwrap();
            let daemon = pair_directory.join("splinterd");
            let client = pair_directory.join("splinterm");
            fs::write(&daemon, format!("daemon-package-bytes-{sequence}")).unwrap();
            fs::write(&client, format!("client-package-bytes-{sequence}")).unwrap();
            for path in [&daemon, &client] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let pair = ExecutableSourcePair::new(daemon, client).unwrap();
            let policy = ExecutableSnapshotPolicy {
                expected_owner_uid: rustix::process::geteuid().as_raw(),
            };
            let rollback =
                RetainedRollbackExecutables::capture_declared_for_test(&pair, policy).unwrap();
            let snapshots =
                HandoffExecutableSnapshots::materialize(&pair, &rollback, policy).unwrap();
            let capabilities = capabilities();
            let identity = derive_pair_build_identity(
                "1234567890abcdef1234567890abcdef12345678",
                BuildProvenanceKind::LocalCommittedHead,
                "0.2.3-beta1",
                capabilities,
            )
            .unwrap();
            let record = directory.join("package-provenance.json");
            write_record(&record, snapshots.forward(), identity);
            Self {
                directory,
                snapshots,
                record,
                capabilities,
                identity,
            }
        }

        fn preflight(&self, pair: &SealedExecutablePair) -> ExecutablePairPreflight {
            ExecutablePairPreflight {
                pair_build_identity: self.identity,
                pair_build_version: BuildVersion::new(0, 2, 3),
                capabilities: self.capabilities,
                snapshots: ExecutablePairBinding::from_snapshots(pair),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn capabilities() -> HandoffCapabilities {
        let exact = |value| VersionRange::new(value, value).unwrap();
        HandoffCapabilities {
            private_protocol: exact(35),
            handoff_protocol: exact(1),
            terminal_checkpoint: exact(1),
            descriptor_manifest: exact(1),
        }
    }

    fn hex(bytes: [u8; 32]) -> String {
        bytes
            .iter()
            .fold(String::with_capacity(64), |mut output, byte| {
                write!(output, "{byte:02x}").unwrap();
                output
            })
    }

    fn write_record(path: &Path, pair: &SealedExecutablePair, identity: BuildIdentity) {
        write_record_with_salt(path, pair, identity, None);
    }

    /// A record naming `salt` (lowercase hexadecimal) as its test build salt.
    fn write_record_with_salt(
        path: &Path,
        pair: &SealedExecutablePair,
        identity: BuildIdentity,
        salt: Option<&str>,
    ) {
        let mut value = serde_json::json!({
            "schema": 1,
            "package": "splinterm",
            "architecture": PACKAGE_ARCHITECTURE,
            "provenance": "local-committed-head",
            "source_commit": "1234567890abcdef1234567890abcdef12345678",
            "build_version": "0.2.3-beta1",
            "pair_build_identity": hex(identity.as_bytes()),
            "daemon_sha256": hex(pair.daemon().source().sha256),
            "client_sha256": hex(pair.client().source().sha256),
        });
        if let Some(salt) = salt {
            value["integration_test_build_salt"] = serde_json::json!(salt);
        }
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// Plan 0061 D9 (#152 review): the record of a salted `integration-test`
    /// pair verifies when its identity was computed the way verification
    /// computes it and it names the same salt. Without the salt it fails with
    /// the `BuildMismatch` the review found, and any other salt fails too.
    #[cfg(feature = "integration-test")]
    #[test]
    fn a_salted_record_verifies_only_with_its_own_salt() {
        use crate::integration_test_seams::{BUILD_SALT_BYTES, salted_pair_build_identity};

        let fixture = Fixture::new();
        let owner = rustix::process::geteuid().as_raw();
        let forward = fixture.snapshots.forward();
        let salt = [0x5a; BUILD_SALT_BYTES];
        let salted = salted_record_pair_build_identity_for_integration_test(
            "1234567890abcdef1234567890abcdef12345678",
            BuildProvenanceKind::LocalCommittedHead,
            "0.2.3-beta1",
            fixture.capabilities,
            salt,
        )
        .unwrap();
        // What a salted image compiles: its own salt over the unsalted pair.
        assert_eq!(salted, salted_pair_build_identity(fixture.identity, salt));
        assert_ne!(salted, fixture.identity);
        let mut preflight = fixture.preflight(forward);
        preflight.pair_build_identity = salted;
        let salt_hex = "5a".repeat(BUILD_SALT_BYTES);

        write_record_with_salt(&fixture.record, forward, salted, Some(&salt_hex));
        let record = PackageProvenanceRecord::load(&fixture.record, owner).unwrap();
        let validated = record.verify_pair(forward, preflight).unwrap();
        assert_eq!(validated.pair_build_identity, salted);
        validate_package_binding(&validated, forward, preflight).unwrap();
        // The unsalted image of the same build is not this record's pair.
        assert!(matches!(
            record.verify_pair(forward, fixture.preflight(forward)),
            Err(PackageProvenanceError::BuildMismatch)
        ));

        for other in [None, Some("5b".repeat(BUILD_SALT_BYTES))] {
            write_record_with_salt(&fixture.record, forward, salted, other.as_deref());
            let record = PackageProvenanceRecord::load(&fixture.record, owner).unwrap();
            assert!(
                matches!(
                    record.verify_pair(forward, preflight),
                    Err(PackageProvenanceError::BuildMismatch)
                ),
                "{other:?}"
            );
        }
        // One spelling per salt: an explicit zero salt and a malformed one
        // are refused.
        for malformed in [
            "00".repeat(BUILD_SALT_BYTES),
            "5A".repeat(BUILD_SALT_BYTES),
            "5a".repeat(BUILD_SALT_BYTES - 1),
        ] {
            write_record_with_salt(&fixture.record, forward, salted, Some(&malformed));
            assert!(
                matches!(
                    PackageProvenanceRecord::load(&fixture.record, owner),
                    Err(PackageProvenanceError::InvalidRecord)
                ),
                "{malformed}"
            );
        }
        // No salt is spelled by omitting the field, never as `null`.
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&fixture.record).unwrap()).unwrap();
        value["integration_test_build_salt"] = serde_json::Value::Null;
        fs::write(&fixture.record, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(
            PackageProvenanceRecord::load(&fixture.record, owner),
            Err(PackageProvenanceError::Parse(_))
        ));
    }

    /// Shipped builds have no build salt: a record naming one is an unknown
    /// field, so no record can steer shipped verification off the canonical
    /// derivation (Plan 0061 D9).
    #[cfg(not(feature = "integration-test"))]
    #[test]
    fn shipped_builds_refuse_a_record_naming_a_test_build_salt() {
        let fixture = Fixture::new();
        let forward = fixture.snapshots.forward();
        write_record_with_salt(
            &fixture.record,
            forward,
            fixture.identity,
            Some(&"5a".repeat(16)),
        );
        assert!(matches!(
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw()),
            Err(PackageProvenanceError::Parse(_))
        ));
    }

    #[test]
    fn loads_and_binds_exact_package_record_to_snapshot_and_preflight() {
        let fixture = Fixture::new();
        let record =
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .unwrap();
        let validated = record
            .verify_pair(
                fixture.snapshots.forward(),
                fixture.preflight(fixture.snapshots.forward()),
            )
            .unwrap();
        assert_eq!(
            validated.source_commit,
            "1234567890abcdef1234567890abcdef12345678"
        );
        assert_eq!(validated.pair_build_identity, fixture.identity);
    }

    #[test]
    fn validates_both_generations_without_partial_authority() {
        let fixture = Fixture::new();
        let record =
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .unwrap();
        let validated = validate_handoff_package_provenance(
            &record,
            &record,
            &fixture.snapshots,
            fixture.preflight(fixture.snapshots.forward()),
            fixture.preflight(fixture.snapshots.rollback()),
        )
        .unwrap();
        assert_ne!(validated.forward, validated.rollback);
        validated
            .validate_against(
                &fixture.snapshots,
                fixture.preflight(fixture.snapshots.forward()),
                fixture.preflight(fixture.snapshots.rollback()),
            )
            .unwrap();

        let other = Fixture::new();
        assert!(matches!(
            validated.validate_against(
                &other.snapshots,
                other.preflight(other.snapshots.forward()),
                other.preflight(other.snapshots.rollback()),
            ),
            Err(PackageProvenanceError::BuildMismatch)
        ));
        let other_record =
            PackageProvenanceRecord::load(&other.record, rustix::process::geteuid().as_raw())
                .unwrap();
        assert!(matches!(
            validate_handoff_package_provenance(
                &record,
                &other_record,
                &fixture.snapshots,
                fixture.preflight(fixture.snapshots.forward()),
                fixture.preflight(fixture.snapshots.rollback()),
            ),
            Err(PackageProvenanceError::ExecutableMismatch)
        ));
    }

    #[test]
    fn rebinding_rejects_capability_ranges_outside_the_package_identity() {
        fn exact(value: u16) -> VersionRange {
            VersionRange::new(value, value).unwrap()
        }

        let fixture = Fixture::new();
        let record =
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .unwrap();
        let validated = validate_handoff_package_provenance(
            &record,
            &record,
            &fixture.snapshots,
            fixture.preflight(fixture.snapshots.forward()),
            fixture.preflight(fixture.snapshots.rollback()),
        )
        .unwrap();
        for mutate in [
            (|capabilities: &mut HandoffCapabilities| capabilities.private_protocol = exact(36))
                as fn(&mut HandoffCapabilities),
            |capabilities| capabilities.handoff_protocol = VersionRange::new(1, 2).unwrap(),
            |capabilities| capabilities.terminal_checkpoint = exact(2),
            |capabilities| capabilities.descriptor_manifest = exact(2),
        ] {
            for forward in [true, false] {
                let mut forward_preflight = fixture.preflight(fixture.snapshots.forward());
                let mut rollback_preflight = fixture.preflight(fixture.snapshots.rollback());
                // Snapshots, version, and identity stay exactly as validated.
                mutate(if forward {
                    &mut forward_preflight.capabilities
                } else {
                    &mut rollback_preflight.capabilities
                });
                assert!(matches!(
                    validated.validate_against(
                        &fixture.snapshots,
                        forward_preflight,
                        rollback_preflight,
                    ),
                    Err(PackageProvenanceError::BuildMismatch)
                ));
            }
        }
    }

    #[test]
    fn rejects_manifest_symlinks_unsafe_modes_bounds_and_unpacked_records() {
        let fixture = Fixture::new();
        assert!(
            PackageProvenanceRecord::load(
                &fixture.record,
                rustix::process::geteuid().as_raw().wrapping_add(1),
            )
            .is_err()
        );
        let link = fixture.directory.join("link.json");
        symlink(&fixture.record, &link).unwrap();
        assert!(PackageProvenanceRecord::load(&link, rustix::process::geteuid().as_raw()).is_err());

        fs::set_permissions(&fixture.record, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .is_err()
        );
        fs::set_permissions(&fixture.record, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(
            &fixture.record,
            vec![b'x'; MAX_PACKAGE_PROVENANCE_BYTES + 1],
        )
        .unwrap();
        assert!(
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .is_err()
        );

        let value = serde_json::json!({
            "schema": 1,
            "package": "splinterm",
            "architecture": PACKAGE_ARCHITECTURE,
            "provenance": "unpackaged",
            "source_commit": ZERO_COMMIT,
            "build_version": "0.2.3",
            "pair_build_identity": "11".repeat(32),
            "daemon_sha256": "22".repeat(32),
            "client_sha256": "33".repeat(32),
        });
        fs::write(&fixture.record, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw()),
            Err(PackageProvenanceError::Unpackaged)
        ));
    }

    #[test]
    fn rejects_each_malformed_or_mislabelled_record_field() {
        let path = Path::new("/usr/share/splinterm/package-provenance-v1.json");
        let valid = serde_json::json!({
            "schema": 1,
            "package": "splinterm",
            "architecture": PACKAGE_ARCHITECTURE,
            "provenance": "release-candidate",
            "source_commit": "a".repeat(40),
            "build_version": "0.2.0",
            "pair_build_identity": "11".repeat(32),
            "daemon_sha256": "22".repeat(32),
            "client_sha256": "33".repeat(32),
        });
        let parse = |value: &serde_json::Value| {
            serde_json::from_value::<PackageProvenanceWire>(value.clone())
                .map_err(PackageProvenanceError::Parse)
                .and_then(|wire| PackageProvenanceRecord::from_wire(path, wire))
        };
        parse(&valid).unwrap();

        let mut unknown = valid.clone();
        unknown["extra"] = serde_json::json!(true);
        assert!(matches!(
            parse(&unknown),
            Err(PackageProvenanceError::Parse(_))
        ));

        let mut zero_commit = valid.clone();
        zero_commit["source_commit"] = serde_json::json!(ZERO_COMMIT);
        assert!(matches!(
            parse(&zero_commit),
            Err(PackageProvenanceError::Unpackaged)
        ));

        for (field, value) in [
            ("schema", serde_json::json!(2)),
            ("package", serde_json::json!("splinterm-mcp")),
            ("architecture", serde_json::json!("aarch64")),
            ("provenance", serde_json::json!("custom")),
            ("source_commit", serde_json::json!("A".repeat(40))),
            ("build_version", serde_json::json!("0.2")),
            ("pair_build_identity", serde_json::json!("00".repeat(32))),
            ("daemon_sha256", serde_json::json!("AA".repeat(32))),
            ("client_sha256", serde_json::json!("33".repeat(31))),
        ] {
            let mut record = valid.clone();
            record[field] = value;
            assert!(
                matches!(parse(&record), Err(PackageProvenanceError::InvalidRecord)),
                "{field}"
            );
        }
    }

    #[test]
    fn rejects_each_package_preflight_and_executable_substitution() {
        let fixture = Fixture::new();
        let record =
            PackageProvenanceRecord::load(&fixture.record, rustix::process::geteuid().as_raw())
                .unwrap();
        let mut preflight = fixture.preflight(fixture.snapshots.forward());
        preflight.pair_build_identity = BuildIdentity::new([7; 32]).unwrap();
        assert!(matches!(
            record.verify_pair(fixture.snapshots.forward(), preflight),
            Err(PackageProvenanceError::BuildMismatch)
        ));
        let mut preflight = fixture.preflight(fixture.snapshots.forward());
        preflight.pair_build_version.patch += 1;
        assert!(matches!(
            record.verify_pair(fixture.snapshots.forward(), preflight),
            Err(PackageProvenanceError::BuildMismatch)
        ));

        let other = Fixture::new();
        assert!(matches!(
            record.verify_pair(
                other.snapshots.forward(),
                other.preflight(other.snapshots.forward()),
            ),
            Err(PackageProvenanceError::ExecutableMismatch)
        ));
    }

    #[test]
    fn locates_records_only_beside_packaged_daemons() {
        assert_eq!(
            package_provenance_path(Path::new("/usr/bin/splinterd")).unwrap(),
            Path::new("/usr/share/splinterm/package-provenance-v1.json")
        );
        assert_eq!(
            package_provenance_path(Path::new(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-splinterm-0.2.0/bin/splinterd"
            ))
            .unwrap(),
            Path::new(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-splinterm-0.2.0/share/splinterm/package-provenance-v1.json"
            )
        );
        for daemon in [
            "usr/bin/splinterd",
            "/usr/bin/splinterm",
            "/usr/local/bin/splinterd",
            "/opt/splinterm/bin/splinterd",
            "/nix/store/bin/splinterd",
            "/nix/store/output/libexec/bin/splinterd",
            "/nix/store/output/sbin/splinterd",
            "/usr/bin/../bin/splinterd",
        ] {
            assert!(
                matches!(
                    package_provenance_path(Path::new(daemon)),
                    Err(PackageProvenanceError::InvalidPath)
                ),
                "{daemon}"
            );
        }
    }

    #[test]
    fn binds_nix_store_records_to_store_outputs() {
        let wire = |provenance: &str| -> PackageProvenanceWire {
            serde_json::from_value(serde_json::json!({
                "schema": 1,
                "package": "splinterm",
                "architecture": PACKAGE_ARCHITECTURE,
                "provenance": provenance,
                "source_commit": "1234567890abcdef1234567890abcdef12345678",
                "build_version": "0.2.3",
                "pair_build_identity": "11".repeat(32),
                "daemon_sha256": "22".repeat(32),
                "client_sha256": "33".repeat(32),
            }))
            .unwrap()
        };
        let store = Path::new("/nix/store/output/share/splinterm/package-provenance-v1.json");
        let distribution = Path::new("/usr/share/splinterm/package-provenance-v1.json");

        let record = PackageProvenanceRecord::from_wire(store, wire("nix-store")).unwrap();
        assert_eq!(record.kind, BuildProvenanceKind::NixStore);
        for provenance in ["local-committed-head", "release-candidate"] {
            assert!(PackageProvenanceRecord::from_wire(distribution, wire(provenance)).is_ok());
            assert!(matches!(
                PackageProvenanceRecord::from_wire(store, wire(provenance)),
                Err(PackageProvenanceError::LocationMismatch)
            ));
        }
        for location in [
            distribution,
            Path::new("/nix/store/output/nested/share/splinterm/package-provenance-v1.json"),
            Path::new("/nix/store/output/share/splinterm/other.json"),
            Path::new("/nix/store/package-provenance-v1.json"),
        ] {
            assert!(
                matches!(
                    PackageProvenanceRecord::from_wire(location, wire("nix-store")),
                    Err(PackageProvenanceError::LocationMismatch)
                ),
                "{}",
                location.display()
            );
        }
    }

    #[test]
    fn canonical_identity_matches_the_packaging_generator_fixture() {
        let identity = derive_pair_build_identity(
            "1234567890abcdef1234567890abcdef12345678",
            BuildProvenanceKind::LocalCommittedHead,
            "0.2.3-beta1",
            capabilities(),
        )
        .unwrap();
        assert_eq!(
            hex(identity.as_bytes()),
            "a4a4cef437c25147d8b10c08fd3d5715b6fcbc53274e81f8d4efa700ad4f7cac"
        );
    }

    #[test]
    fn compile_time_identity_matches_the_injected_build_provenance() {
        let compiled = compiled_build_provenance(capabilities()).unwrap();
        assert_eq!(compiled.kind.as_str(), env!("SPLINTERM_BUILD_PROVENANCE"));
        assert_eq!(compiled.source_commit, env!("SPLINTERM_BUILD_COMMIT"));
        assert_eq!(
            compiled.pair_build_identity,
            derive_pair_build_identity(
                compiled.source_commit,
                compiled.kind,
                compiled.build_version,
                capabilities(),
            )
            .unwrap()
        );
        if compiled.kind == BuildProvenanceKind::Unpackaged {
            assert_eq!(compiled.source_commit, ZERO_COMMIT);
        } else {
            assert_ne!(compiled.source_commit, ZERO_COMMIT);
        }
    }

    #[test]
    fn from_adopted_rollback_admits_non_nix_packaged_and_rejects_nix_and_unpackaged() {
        let fixture = Fixture::new();
        let pair = fixture.snapshots.rollback();
        let caps = capabilities();
        let commit = "1234567890abcdef1234567890abcdef12345678";
        let version = "0.4.0";

        let make_inputs = |kind: BuildProvenanceKind| {
            #[cfg(feature = "integration-test")]
            let salt = crate::integration_test_seams::build_salt();
            #[cfg(not(feature = "integration-test"))]
            let salt = ();
            let identity = recorded_pair_build_identity(commit, kind, version, caps, salt).unwrap();
            let preflight = crate::handoff_compatibility::ExecutablePairPreflight {
                pair_build_identity: identity,
                pair_build_version: parse_build_version(version).unwrap(),
                capabilities: caps,
                snapshots: ExecutablePairBinding::from_snapshots(pair),
            };
            let compiled = CompiledBuildProvenance {
                source_commit: commit,
                kind,
                build_version: version,
                pair_build_identity: identity,
            };
            (preflight, compiled)
        };

        for admitted in [
            BuildProvenanceKind::LocalCommittedHead,
            BuildProvenanceKind::ReleaseCandidate,
        ] {
            let (preflight, compiled) = make_inputs(admitted);
            let validated = ValidatedPackageProvenance::from_adopted_rollback(
                fixture.record.clone(),
                pair,
                preflight,
                compiled,
            )
            .expect("non-Nix packaged rollback pair must validate");
            assert_eq!(validated.kind, admitted);
            assert_eq!(validated.pair_build_identity, compiled.pair_build_identity);
        }

        for rejected in [
            BuildProvenanceKind::NixStore,
            BuildProvenanceKind::Unpackaged,
        ] {
            let (preflight, compiled) = make_inputs(rejected);
            assert!(matches!(
                ValidatedPackageProvenance::from_adopted_rollback(
                    fixture.record.clone(),
                    pair,
                    preflight,
                    compiled,
                ),
                Err(PackageProvenanceError::LocationMismatch)
            ));
        }
    }
}
