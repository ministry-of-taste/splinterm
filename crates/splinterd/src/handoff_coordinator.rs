//! Startup retention of the running packaged daemon/client rollback authority,
//! and per-attempt preparation of the installed forward pair beside it.
//!
//! This is deliberately preparation-only. It does not build a checkpoint or
//! descriptor manifest, quiesce live PTYs, execute a forward image, publish a
//! generation, or claim candidate descriptors. It also owns the fail-closed
//! handoff phase machine and the exclusive single-threaded process guard that
//! both sides of the exec boundary hold across descriptor-table work.

use std::{
    ffi::OsStr,
    fs, io,
    marker::PhantomData,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, fstat, openat2};
use thiserror::Error;

use crate::{
    executable_snapshot::{
        ExecutableSnapshotError, ExecutableSnapshotPolicy, ExecutableSourcePair,
        HandoffExecutableSnapshots, PACKAGED_OWNER_UID, RetainedRollbackExecutables,
        SealedExecutablePair,
    },
    handoff_compatibility::{
        CompatibilityError, ExecutablePairBinding, ExecutablePairPreflight, NegotiatedHandoff,
        RunningHandoffGeneration, negotiate_handoff,
    },
    handoff_manifest::ManifestKind,
    handoff_preflight::{
        PreflightError, PreflightGeneration, compiled_handoff_generation, preflight_sealed_pair,
    },
    install_prefix::InstallPrefix,
    package_provenance::{
        BuildProvenanceKind, PackageProvenanceError, PackageProvenanceRecord,
        ValidatedPackageProvenance, is_nix_store_bin_prefix, package_provenance_path,
    },
};

/// Optional environment variable pointing to an explicit trusted Nix profile
/// `bin/` directory (e.g. a user-configured Nix profile) for Nix live upgrades.
pub const NIX_PROFILE_BIN_ENV: &str = "SPLINTERD_NIX_PROFILE_BIN";
const NIX_SYSTEM_PROFILE_BIN: &str = "/run/current-system/sw/bin";
const NIX_PER_USER_PROFILES_ROOT: &str = "/etc/profiles/per-user";
const NIX_STORE_ROOT: &str = "/nix/store";

static HANDOFF_PROCESS_GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
const PROCESS_GUARD_RETRY_INITIAL: Duration = Duration::from_millis(1);
const PROCESS_GUARD_RETRY_MAX: Duration = Duration::from_millis(10);

/// One explicit handoff generation phase.
///
/// The old and candidate generations construct separate lifecycle values across
/// exec. Transitions encode the rollback boundary: once adoption commits, no
/// transition back to cooperative rollback is valid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(
    dead_code,
    reason = "the complete transition boundary lands before each coordinator call site"
)]
pub(crate) enum HandoffPhase {
    /// The old generation serves normally; no handoff is in progress.
    OldRunning,
    /// The old generation is building checkpoint and manifest authority.
    Preparing,
    /// The old generation fences lifecycle work. Before `RuntimeStopped`, the
    /// coordinator that drives this phase must also drain or fence retiring
    /// Splint processes and held unused-close claims, which leave the runtime
    /// registry before their processes are reaped.
    Quiescing,
    /// Tokio and every live runtime are stopped; the process is single-threaded.
    RuntimeStopped,
    /// The bounded descriptor allowlist is inheritable for exec.
    InheritancePrepared,
    /// The candidate owns the complete inherited descriptor set.
    CandidateClaimed,
    /// The candidate verified and staged every inherited authority.
    AdoptionStaged,
    /// The candidate adopted the staged authority; rollback is closed.
    Committed,
    /// The candidate published its generation.
    Published,
    /// The candidate is returning authority to the rollback generation.
    RollingBack,
    /// The handoff failed terminally.
    Failed,
}

/// Fail-closed state machine for one side of a daemon handoff exec boundary.
///
/// Deliberately neither `Clone` nor `Copy`: the lifecycle is uniquely owned,
/// so committing advances the only rollback-capable value and no stale copy
/// can later roll back.
///
/// A candidate's lifecycle knows the kind of manifest that activated it
/// (Plan 0061 M3.11). Only a forward candidate has a rollback edge: a
/// rollback generation that fails before its commit has nothing older to
/// return to, so its pre-commit failure edge leads to `Failed`, never to
/// `RollingBack`, and the rollback executor refuses every lifecycle that is
/// not rolling back. No edge reaches `RollingBack` from `Committed`.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct HandoffLifecycle {
    phase: HandoffPhase,
    /// Whether a failure before commit may roll back: true only for a
    /// candidate a forward manifest activated.
    rollback_edge: bool,
}

impl HandoffLifecycle {
    #[must_use]
    pub(crate) const fn old_running() -> Self {
        Self {
            phase: HandoffPhase::OldRunning,
            rollback_edge: false,
        }
    }

    /// A candidate that claimed the descriptors a manifest of `kind` names.
    #[must_use]
    pub(crate) const fn candidate_claimed(kind: ManifestKind) -> Self {
        Self {
            phase: HandoffPhase::CandidateClaimed,
            rollback_edge: matches!(kind, ManifestKind::Forward),
        }
    }

    #[must_use]
    pub(crate) const fn phase(&self) -> HandoffPhase {
        self.phase
    }

    /// Takes the pre-commit failure edge from a phase that stages or adopts:
    /// `RollingBack` for a forward candidate, `Failed` for a rollback
    /// generation, which has no rollback edge. Every other phase is left
    /// unchanged, so after commit this cannot reach rollback. Returns the
    /// phase the lifecycle ends in.
    pub(crate) fn refuse_before_commit(&mut self) -> HandoffPhase {
        let next = if self.rollback_edge {
            HandoffPhase::RollingBack
        } else {
            HandoffPhase::Failed
        };
        if matches!(
            self.phase,
            HandoffPhase::CandidateClaimed | HandoffPhase::AdoptionStaged
        ) {
            // Valid by the table in `transition` from both phases, for the
            // edge this lifecycle's kind selects.
            let _ = self.transition(next);
        }
        self.phase
    }

    /// Advances to `next` only along a defined handoff edge.
    pub(crate) fn transition(&mut self, next: HandoffPhase) -> Result<(), HandoffCoordinatorError> {
        use HandoffPhase as P;

        // Each phase by the phases it may be entered from.
        let valid = match next {
            P::Preparing => self.phase == P::OldRunning,
            P::Quiescing => self.phase == P::Preparing,
            P::RuntimeStopped => self.phase == P::Quiescing,
            P::InheritancePrepared => self.phase == P::RuntimeStopped,
            P::OldRunning => matches!(
                self.phase,
                P::Preparing | P::Quiescing | P::RuntimeStopped | P::InheritancePrepared
            ),
            P::CandidateClaimed => false,
            P::AdoptionStaged => self.phase == P::CandidateClaimed,
            P::Committed => self.phase == P::AdoptionStaged,
            P::Published => self.phase == P::Committed,
            // The only edges into rollback, before commit, and only for a
            // forward candidate.
            P::RollingBack => {
                self.rollback_edge && matches!(self.phase, P::CandidateClaimed | P::AdoptionStaged)
            }
            // A rollback generation's pre-commit failure, a failure after
            // commit, and a failed rollback.
            P::Failed => matches!(
                self.phase,
                P::CandidateClaimed
                    | P::AdoptionStaged
                    | P::Committed
                    | P::Published
                    | P::RollingBack
            ),
        };
        if !valid {
            return Err(HandoffCoordinatorError::InvalidPhaseTransition);
        }
        self.phase = next;
        Ok(())
    }
}

/// Exclusive single-threaded process authority for descriptor-table handoff.
///
/// Acquiring this guard proves that exactly one thread exists at the observation
/// point and prevents a competing Splinterm handoff critical section. The owner
/// must not create another thread while it is held. The guard is intentionally
/// neither `Send` nor `Sync`, keeping the pre/post-exec critical section on its
/// acquiring thread.
#[derive(Debug)]
#[doc(hidden)]
pub struct HandoffProcessGuard {
    _not_send_or_sync: PhantomData<Rc<()>>,
}

impl HandoffProcessGuard {
    /// Acquires exclusive handoff authority in an observed single-threaded
    /// process.
    ///
    /// The thread observation is one close-on-exec procfs directory read,
    /// closed before this returns.
    ///
    /// # Errors
    /// Rejects a competing handoff, an unreadable process thread table, or any
    /// process with other live threads.
    pub fn acquire() -> Result<Self, HandoffCoordinatorError> {
        Self::acquire_with(process_thread_count)
    }

    /// Acquires the guard like [`Self::acquire`], retrying until `deadline`
    /// while other threads are still exiting.
    ///
    /// The kernel reaps a thread shortly after `pthread_join` returns, so a
    /// joined thread can stay listed in `/proc/self/task` for a moment. Only
    /// an observed thread count above one is retried, with a short backoff.
    /// A competing guard or an unreadable thread table fails at once. The
    /// guard is never held between attempts, and at least one observation is
    /// made even when `deadline` has already passed.
    ///
    /// # Errors
    /// As [`Self::acquire`]; a timeout reports the last observed count.
    pub fn acquire_until(deadline: Instant) -> Result<Self, HandoffCoordinatorError> {
        Self::acquire_until_with(deadline, process_thread_count)
    }

    pub(crate) fn acquire_until_with(
        deadline: Instant,
        mut observe_threads: impl FnMut() -> io::Result<usize>,
    ) -> Result<Self, HandoffCoordinatorError> {
        let mut pause = PROCESS_GUARD_RETRY_INITIAL;
        loop {
            match Self::acquire_with(&mut observe_threads) {
                Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed }) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed });
                    }
                    thread::sleep(pause.min(remaining));
                    pause = pause.saturating_mul(2).min(PROCESS_GUARD_RETRY_MAX);
                }
                result => return result,
            }
        }
    }

    pub(crate) fn acquire_with(
        observe_threads: impl FnOnce() -> io::Result<usize>,
    ) -> Result<Self, HandoffCoordinatorError> {
        HANDOFF_PROCESS_GUARD_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| HandoffCoordinatorError::ProcessGuardActive)?;
        let observed = match observe_threads() {
            Ok(observed) => observed,
            Err(error) => {
                HANDOFF_PROCESS_GUARD_ACTIVE.store(false, Ordering::Release);
                return Err(HandoffCoordinatorError::InspectProcessThreads(error));
            }
        };
        if observed != 1 {
            HANDOFF_PROCESS_GUARD_ACTIVE.store(false, Ordering::Release);
            return Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed });
        }
        Ok(Self {
            _not_send_or_sync: PhantomData,
        })
    }
}

impl Drop for HandoffProcessGuard {
    fn drop(&mut self) {
        let was_active = HANDOFF_PROCESS_GUARD_ACTIVE.swap(false, Ordering::AcqRel);
        debug_assert!(was_active, "handoff process guard released exactly once");
    }
}

fn process_thread_count() -> io::Result<usize> {
    std::fs::read_dir("/proc/self/task")?.try_fold(0_usize, |count, entry| {
        entry.map(|_| count.saturating_add(1))
    })
}

/// Complete rollback authority retained before package paths can be replaced.
#[derive(Debug)]
pub struct RollbackHandoffAuthority {
    executables: RetainedRollbackExecutables,
    preflight: ExecutablePairPreflight,
    provenance: ValidatedPackageProvenance,
    lifecycle: HandoffLifecycle,
}

impl RollbackHandoffAuthority {
    /// Captures the running installed pair and binds it to packaged provenance.
    ///
    /// This runs synchronously during startup, before Tokio, listeners,
    /// connection tasks, or live PTY runtimes exist, so the running pair is
    /// sealed before a package upgrade can replace it, and nothing else can
    /// create or close descriptors meanwhile. The exclusive
    /// [`HandoffProcessGuard`] enforces one thread from the first executable
    /// capture through preflight and provenance binding. Sealed preflight no
    /// longer depends on that quiet (Plan 0061 D2): forward preparation runs it
    /// beside a serving daemon.
    ///
    /// # Errors
    ///
    /// Fails closed if the installed executable pair, sealed execution, or
    /// package record cannot be authenticated as one exact running generation,
    /// or if the process is not single-threaded once a package record exists.
    pub fn prepare_installed() -> Result<Self, HandoffCoordinatorError> {
        let daemon = std::env::current_exe().map_err(HandoffCoordinatorError::CurrentExecutable)?;
        let daemon =
            std::fs::canonicalize(daemon).map_err(HandoffCoordinatorError::CurrentExecutable)?;
        // Locating the record first rejects development and test daemons before
        // either executable is copied.
        let record_path =
            package_provenance_path(&daemon).map_err(|_| HandoffCoordinatorError::NotPackaged)?;
        // Dirty-tree builds install the pair without a record on purpose.
        let record = match PackageProvenanceRecord::load(&record_path, PACKAGED_OWNER_UID) {
            Err(PackageProvenanceError::Open { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                return Err(HandoffCoordinatorError::NotPackaged);
            }
            record => record?,
        };
        // Development daemons return above without the guard, so only a
        // packaged pair's capture and sealed preflight need one thread.
        let _process_guard = HandoffProcessGuard::acquire()?;
        let source = installed_source_pair(&daemon)?;
        let executables = RetainedRollbackExecutables::capture(
            &source,
            ExecutableSnapshotPolicy {
                expected_owner_uid: PACKAGED_OWNER_UID,
            },
        )?;
        prepare_with_preflight(executables, &record, |pair| {
            preflight_sealed_pair(pair, PreflightGeneration::Rollback)
        })
    }

    /// Re-establishes rollback authority after a live handoff commit from the
    /// adopted generation's retained sealed memfd pair and installed package
    /// provenance, enabling chained consecutive live upgrades without a restart.
    ///
    /// On an in-place distribution rollback (`rollback == true` outside
    /// `/nix/store`), the forward package already replaced the on-disk
    /// `package-provenance-v1.json`; in that case the adopted rollback pair is
    /// verified directly against the running binary's compiled provenance.
    ///
    /// # Errors
    /// Fails closed when the adopted prefix disagrees with the retained pair,
    /// the installed provenance record is missing or invalid, or the compiled
    /// generation does not match the verified package record.
    pub fn from_adopted(
        executables: RetainedRollbackExecutables,
        install_prefix: &InstallPrefix,
        rollback: bool,
    ) -> Result<Self, HandoffCoordinatorError> {
        if !install_prefix.names_pair(executables.pair()) {
            return Err(HandoffCoordinatorError::InvalidInstalledPair);
        }
        let record_path = package_provenance_path(&install_prefix.daemon())
            .map_err(|_| HandoffCoordinatorError::NotPackaged)?;
        let running = compiled_handoff_generation()?;
        let preflight = ExecutablePairPreflight {
            pair_build_identity: running.build_identity,
            pair_build_version: running.build_version,
            capabilities: running.capabilities,
            snapshots: ExecutablePairBinding::from_snapshots(executables.pair()),
        };
        let verified = load_installed_record(&record_path, PACKAGED_OWNER_UID)
            .and_then(|record| Ok(record.verify_pair(executables.pair(), preflight)?));
        let provenance = match verified {
            Ok(provenance) => provenance,
            Err(error) if !rollback || is_nix_store_bin_prefix(install_prefix.directory()) => {
                return Err(error);
            }
            Err(_) => {
                let compiled =
                    crate::package_provenance::compiled_build_provenance(running.capabilities)?;
                ValidatedPackageProvenance::from_adopted_rollback(
                    record_path,
                    executables.pair(),
                    preflight,
                    compiled,
                )?
            }
        };
        Ok(Self {
            executables,
            preflight,
            provenance,
            lifecycle: HandoffLifecycle::old_running(),
        })
    }

    /// Re-establishes rollback authority from an adopted pair, an already-loaded
    /// provenance record, and the running generation's contract.
    ///
    /// # Errors
    /// Fails closed when the provenance record does not verify the adopted pair
    /// against `running`.
    pub fn from_adopted_with_record(
        executables: RetainedRollbackExecutables,
        record: &PackageProvenanceRecord,
        running: RunningHandoffGeneration,
    ) -> Result<Self, HandoffCoordinatorError> {
        let preflight = ExecutablePairPreflight {
            pair_build_identity: running.build_identity,
            pair_build_version: running.build_version,
            capabilities: running.capabilities,
            snapshots: ExecutablePairBinding::from_snapshots(executables.pair()),
        };
        let provenance = record.verify_pair(executables.pair(), preflight)?;
        Ok(Self {
            executables,
            preflight,
            provenance,
            lifecycle: HandoffLifecycle::old_running(),
        })
    }

    #[must_use]
    pub const fn pair(&self) -> &SealedExecutablePair {
        self.executables.pair()
    }

    #[must_use]
    pub const fn preflight(&self) -> ExecutablePairPreflight {
        self.preflight
    }

    #[must_use]
    pub const fn provenance(&self) -> &ValidatedPackageProvenance {
        &self.provenance
    }

    #[must_use]
    pub fn running_generation(&self) -> RunningHandoffGeneration {
        debug_assert_eq!(self.lifecycle.phase(), HandoffPhase::OldRunning);
        RunningHandoffGeneration {
            build_identity: self.preflight.pair_build_identity,
            build_version: self.preflight.pair_build_version,
            capabilities: self.preflight.capabilities,
        }
    }

    /// Prepares the installed forward pair for one handoff attempt, borrowing
    /// this rollback authority.
    ///
    /// The forward candidate is whatever is installed now at the paths this
    /// authority was captured from: `splinterd` and the adjacent `splinterm`,
    /// where a package upgrade replaces them. The daemon retains this authority
    /// only when those recorded paths are its installed prefix's, so nothing
    /// here re-resolves the running executable. Both are opened without following
    /// symlinks and must be root-owned, regular, executable, writable by no
    /// group or other user, and unchanged across their copy, exactly as the
    /// rollback capture requires. The package record beside them is located
    /// and loaded as at startup, then bound to the sealed forward pair and its
    /// authenticated forward preflight. Finally the forward, running, and
    /// rollback contracts must negotiate one handoff.
    ///
    /// The rollback pair is shared, not consumed: every failure, and dropping
    /// the result, leaves this authority intact for the next attempt.
    ///
    /// Sealed preflight runs and waits for two children, so async callers run
    /// this on a blocking thread. It is safe while the daemon serves (Plan
    /// 0061 D2); see the descriptor discipline in [`crate::handoff_preflight`].
    ///
    /// # Errors
    ///
    /// [`HandoffCoordinatorError::NoInstalledUpgrade`] when the installed pair
    /// is the running build, and
    /// [`HandoffCoordinatorError::NoInstalledPackageRecord`] when no package
    /// record is installed beside it. Otherwise fails closed on a missing, replaced,
    /// unsafe, or mutating forward source, a copy, digest, or seal failure, a
    /// failed or mismatched preflight, a package record that does not describe
    /// the sealed pair, or an incompatible contract.
    pub fn prepare_forward_installed(
        &self,
    ) -> Result<ForwardHandoffAuthority, HandoffCoordinatorError> {
        let daemon = &self.pair().daemon().source().path;
        let is_nix = self.provenance.kind == BuildProvenanceKind::NixStore
            || daemon.parent().is_some_and(is_nix_store_bin_prefix);
        let (source, record) = if is_nix {
            let profiles = trusted_nix_profile_bins();
            resolve_nix_forward_source_in(
                &profiles,
                Path::new(NIX_STORE_ROOT),
                PACKAGED_OWNER_UID,
                self.pair(),
            )?
        } else {
            let source = installed_source_pair(daemon)?;
            let record =
                load_installed_record(&package_provenance_path(daemon)?, PACKAGED_OWNER_UID)?;
            (source, record)
        };
        self.prepare_forward(
            &source,
            &record,
            ExecutableSnapshotPolicy {
                expected_owner_uid: PACKAGED_OWNER_UID,
            },
            |pair| preflight_sealed_pair(pair, PreflightGeneration::Forward),
        )
    }

    fn prepare_forward(
        &self,
        source: &ExecutableSourcePair,
        record: &PackageProvenanceRecord,
        policy: ExecutableSnapshotPolicy,
        preflight: impl FnOnce(&SealedExecutablePair) -> Result<ExecutablePairPreflight, PreflightError>,
    ) -> Result<ForwardHandoffAuthority, HandoffCoordinatorError> {
        if self.lifecycle.phase() != HandoffPhase::OldRunning {
            return Err(HandoffCoordinatorError::UnexpectedPhase);
        }
        let snapshots = HandoffExecutableSnapshots::materialize(source, &self.executables, policy)?;
        let (forward, running) = (snapshots.forward(), self.pair());
        // Exactly the running images: nothing to hand off to, so spawn nothing.
        if forward.daemon().source().sha256 == running.daemon().source().sha256
            && forward.client().source().sha256 == running.client().source().sha256
        {
            return Err(HandoffCoordinatorError::NoInstalledUpgrade);
        }
        let forward_preflight = preflight(forward)?;
        let provenance = record.verify_pair(forward, forward_preflight)?;
        // A different image of the same authenticated build, such as a local
        // rebuild of the running commit, is the running generation too.
        if forward_preflight.pair_build_identity == self.preflight.pair_build_identity {
            return Err(HandoffCoordinatorError::NoInstalledUpgrade);
        }
        let negotiated = negotiate_handoff(
            self.running_generation(),
            forward_preflight,
            self.preflight,
            &snapshots,
        )?;
        Ok(ForwardHandoffAuthority {
            snapshots,
            preflight: forward_preflight,
            provenance,
            negotiated,
        })
    }
}

/// One attempt's complete forward authority: the sealed installed forward
/// pair beside its own handle on the retained rollback pair, the forward pair's
/// authenticated preflight and package provenance, and the contract all three
/// generations negotiated.
///
/// Dropping it closes only this attempt's descriptors; the retained rollback
/// authority keeps its own.
#[derive(Debug)]
pub struct ForwardHandoffAuthority {
    snapshots: HandoffExecutableSnapshots,
    preflight: ExecutablePairPreflight,
    provenance: ValidatedPackageProvenance,
    negotiated: NegotiatedHandoff,
}

impl ForwardHandoffAuthority {
    #[must_use]
    pub const fn snapshots(&self) -> &HandoffExecutableSnapshots {
        &self.snapshots
    }

    #[must_use]
    pub const fn preflight(&self) -> ExecutablePairPreflight {
        self.preflight
    }

    #[must_use]
    pub const fn provenance(&self) -> &ValidatedPackageProvenance {
        &self.provenance
    }

    #[must_use]
    pub const fn negotiated(&self) -> NegotiatedHandoff {
        self.negotiated
    }
}

#[derive(Debug, Error)]
pub enum HandoffCoordinatorError {
    #[error("cannot resolve the running daemon executable: {0}")]
    CurrentExecutable(#[source] io::Error),
    #[error("the running daemon is not installed from a package")]
    NotPackaged,
    #[error("the running daemon is not an installed splinterd executable")]
    InvalidInstalledPair,
    #[error("another daemon handoff process guard is already active")]
    ProcessGuardActive,
    #[error("cannot inspect daemon process threads: {0}")]
    InspectProcessThreads(#[source] io::Error),
    #[error("daemon handoff requires exactly one thread, observed {observed}")]
    ProcessNotSingleThreaded { observed: usize },
    #[error("invalid daemon handoff phase transition")]
    InvalidPhaseTransition,
    #[error("daemon handoff authority is in an unexpected phase")]
    UnexpectedPhase,
    #[error("the installed daemon is the running build; there is nothing to hand off to")]
    NoInstalledUpgrade,
    #[error("the installed daemon has no package record, as after a dirty-tree install")]
    NoInstalledPackageRecord,
    #[error(transparent)]
    Compatibility(#[from] CompatibilityError),
    #[error(transparent)]
    Snapshot(#[from] ExecutableSnapshotError),
    #[error(transparent)]
    Preflight(#[from] PreflightError),
    #[error(transparent)]
    Provenance(#[from] PackageProvenanceError),
}

/// Loads the package record now installed beside the forward pair. An absent
/// record, which a dirty-tree install over a packaged daemon leaves, is named
/// as such rather than as a generic load failure.
fn load_installed_record(
    path: &Path,
    owner_uid: u32,
) -> Result<PackageProvenanceRecord, HandoffCoordinatorError> {
    match PackageProvenanceRecord::load(path, owner_uid) {
        Err(PackageProvenanceError::Open { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Err(HandoffCoordinatorError::NoInstalledPackageRecord)
        }
        record => Ok(record?),
    }
}

fn trusted_nix_profile_bins() -> Vec<PathBuf> {
    let mut profiles = Vec::with_capacity(3);
    if let Some(configured) = std::env::var_os(NIX_PROFILE_BIN_ENV)
        && !configured.is_empty()
    {
        let path = PathBuf::from(configured);
        if valid_profile_bin_path(&path) {
            profiles.push(path);
        }
    }
    profiles.push(PathBuf::from(NIX_SYSTEM_PROFILE_BIN));
    if let Some(user) = current_passwd_username() {
        profiles.push(Path::new(NIX_PER_USER_PROFILES_ROOT).join(user).join("bin"));
    }
    profiles
}

/// Find the trusted client of the daemon on a local upgrade socket after
/// switching Nix profiles. No path supplied by the peer can select a program.
/// Search profile links only, never arbitrary (even root-owned) store outputs.
/// A fresh daemon must be the exact installed file. After exec its sealed
/// memfd identifies a build within that trusted set. In both cases the client
/// still has to authenticate by device, inode and process at its own Hello.
#[must_use]
pub fn nix_upgrade_client(pid: u32) -> Option<PathBuf> {
    let own = std::env::current_exe().ok()?;
    if !is_nix_store_bin_prefix(own.parent()?) || own.file_name()? != "splinterm" {
        return None;
    }
    let store = Path::new(NIX_STORE_ROOT);
    verify_nix_store_root(store, PACKAGED_OWNER_UID).ok()?;
    let peer = fs::File::open(format!("/proc/{pid}/exe")).ok()?;
    let client = client_for_peer(
        &peer,
        &upgrade_profile_bins(),
        store,
        PACKAGED_OWNER_UID,
        PeerImage::Daemon,
    )?;
    (client != own).then_some(client)
}

/// A carried Window executes a sealed image. For a *later* rollback it
/// needs its installed sibling again. Select it only within the original
/// package authority, never from a terminal, argv, or the process PATH.
#[must_use]
pub fn rollback_client_for_snapshot() -> Option<PathBuf> {
    use crate::executable_snapshot::REQUIRED_EXECUTABLE_SEALS;
    let peer = fs::File::open("/proc/self/exe").ok()?;
    if !rustix::fs::fcntl_get_seals(&peer)
        .ok()?
        .contains(REQUIRED_EXECUTABLE_SEALS)
    {
        return None;
    }
    let generation = compiled_handoff_generation().ok()?;
    match crate::package_provenance::compiled_build_provenance(generation.capabilities)
        .ok()?
        .kind
    {
        BuildProvenanceKind::NixStore => {
            let store = Path::new(NIX_STORE_ROOT);
            verify_nix_store_root(store, PACKAGED_OWNER_UID).ok()?;
            client_for_peer(
                &peer,
                &upgrade_profile_bins(),
                store,
                PACKAGED_OWNER_UID,
                PeerImage::Client,
            )
        }
        BuildProvenanceKind::Unpackaged => None,
        BuildProvenanceKind::LocalCommittedHead | BuildProvenanceKind::ReleaseCandidate => {
            let client = PathBuf::from("/usr/bin/splinterm");
            let metadata = fs::symlink_metadata(&client).ok()?;
            (metadata.is_file()
                && metadata.uid() == PACKAGED_OWNER_UID
                && metadata.mode() & 0o022 == 0
                && metadata.mode() & 0o111 != 0)
                .then_some(client)
        }
    }
}

fn upgrade_profile_bins() -> Vec<PathBuf> {
    let mut bins = trusted_nix_profile_bins();
    let profiles = Path::new("/nix/var/nix/profiles");
    let systems = profile_generations(profiles, "system");
    for system in &systems {
        bins.push(system.join("sw/bin"));
    }
    if let Some(name) = current_passwd_username() {
        for system in systems {
            bins.push(system.join("etc/profiles/per-user").join(&name).join("bin"));
        }
        let per_user = profiles.join("per-user").join(name);
        bins.extend(
            profile_generations(&per_user, "profile")
                .into_iter()
                .map(|p| p.join("bin")),
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map_or_else(|| PathBuf::from(home).join(".local/state"), PathBuf::from);
        bins.extend(
            profile_generations(&state.join("nix/profiles"), "profile")
                .into_iter()
                .map(|p| p.join("bin")),
        );
    }
    bins
}

// Bound discovery even with years of retained profiles. Only numbered
// generation symlinks are eligible. Never follow arbitrary directory entries.
fn profile_generations(root: &Path, profile: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let prefix = format!("{profile}-");
    let mut generations: Vec<_> = entries
        .take(4096)
        .flatten()
        .filter_map(|entry| {
            let id = entry
                .file_name()
                .to_str()?
                .strip_prefix(&prefix)?
                .strip_suffix("-link")?
                .parse::<u64>()
                .ok()?;
            entry
                .file_type()
                .ok()?
                .is_symlink()
                .then(|| (id, entry.path()))
        })
        .collect();
    generations.sort_unstable_by_key(|(id, _)| std::cmp::Reverse(*id));
    generations
        .into_iter()
        .take(128)
        .map(|(_, path)| path)
        .collect()
}

#[derive(Clone, Copy)]
enum PeerImage {
    Daemon,
    Client,
}

fn client_for_peer(
    peer: &fs::File,
    bins: &[PathBuf],
    store: &Path,
    owner: u32,
    image: PeerImage,
) -> Option<PathBuf> {
    use crate::executable_snapshot::{REQUIRED_EXECUTABLE_SEALS, hash_descriptor};
    let meta = peer.metadata().ok()?;
    let sealed = rustix::fs::fcntl_get_seals(peer)
        .is_ok_and(|seals| seals.contains(REQUIRED_EXECUTABLE_SEALS));
    let digest = if sealed {
        Some(hash_descriptor(&peer.try_clone().ok()?.into(), meta.len()).ok()?)
    } else {
        None
    };
    let mut checked = std::collections::HashSet::new();
    for bin in bins {
        let Ok((pair, record)) = resolve_nix_profile_pair(bin, store, owner) else {
            continue;
        };
        if !checked.insert(pair.daemon().to_path_buf()) {
            continue;
        }
        let (daemon, client) = record.executable_digests();
        if let Some(digest) = digest {
            let expected = match image {
                PeerImage::Daemon => daemon,
                PeerImage::Client => client,
            };
            if digest != expected {
                continue;
            }
        } else {
            let source = match image {
                PeerImage::Daemon => pair.daemon(),
                PeerImage::Client => pair.client(),
            };
            let Ok(md) = fs::metadata(source) else {
                continue;
            };
            if (md.dev(), md.ino()) != (meta.dev(), meta.ino()) {
                continue;
            }
        }
        let matches = |path: &Path, expected| {
            let fd = fs::File::open(path).ok()?;
            let length = fd.metadata().ok()?.len();
            (hash_descriptor(&fd.into(), length).ok()? == expected).then_some(())
        };
        if matches(pair.daemon(), daemon).is_some() && matches(pair.client(), client).is_some() {
            return Some(pair.client().to_owned());
        }
    }
    None
}

fn valid_profile_bin_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 4096
        && !bytes.contains(&0)
        && path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

fn current_passwd_username() -> Option<String> {
    let uid = nix::unistd::Uid::from_raw(rustix::process::geteuid().as_raw());
    let user = nix::unistd::User::from_uid(uid).ok().flatten()?;
    if user.name.is_empty() || user.name.contains('/') || user.name == "." || user.name == ".." {
        return None;
    }
    Some(user.name)
}

/// Resolves a forward `/nix/store/<output>/bin/{splinterd,splinterm}` pair
/// from the ordered list of trusted profile `bin/` directories via `openat2`,
/// verifies store root ownership and `package-provenance-v1.json`, and skips
/// profiles that still point to the running generation.
fn resolve_nix_forward_source_in(
    profile_bins: &[PathBuf],
    store_root: &Path,
    expected_owner_uid: u32,
    running: &SealedExecutablePair,
) -> Result<(ExecutableSourcePair, PackageProvenanceRecord), HandoffCoordinatorError> {
    verify_nix_store_root(store_root, expected_owner_uid)?;
    let mut saw_running_generation = false;
    let mut last_error: Option<HandoffCoordinatorError> = None;
    for profile_bin in profile_bins {
        match resolve_nix_profile_pair(profile_bin, store_root, expected_owner_uid) {
            Ok((source, record)) => {
                if source.daemon() == running.daemon().source().path
                    && source.client() == running.client().source().path
                {
                    saw_running_generation = true;
                    continue;
                }
                return Ok((source, record));
            }
            Err(HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::OpenSource {
                source,
                ..
            })) if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                last_error = Some(error);
            }
        }
    }
    if saw_running_generation {
        return Err(HandoffCoordinatorError::NoInstalledUpgrade);
    }
    Err(last_error.unwrap_or(HandoffCoordinatorError::InvalidInstalledPair))
}

fn verify_nix_store_root(
    store_root: &Path,
    expected_owner_uid: u32,
) -> Result<(), HandoffCoordinatorError> {
    let fd = openat2(
        CWD,
        store_root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::OpenSource {
            path: store_root.to_path_buf(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    let stat = fstat(&fd).map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::InspectSource {
            path: store_root.to_path_buf(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    // `/nix/store` on NixOS is root-owned `1775` (sticky + nixbld group); never
    // world-writable, and owned by `expected_owner_uid`.
    if stat.st_uid != expected_owner_uid
        || stat.st_mode & 0o002 != 0
        || (stat.st_mode & 0o020 != 0 && stat.st_mode & 0o1000 == 0)
    {
        return Err(HandoffCoordinatorError::Snapshot(
            ExecutableSnapshotError::InvalidAuthority {
                path: store_root.to_path_buf(),
            },
        ));
    }
    Ok(())
}

fn resolve_nix_profile_pair(
    profile_bin: &Path,
    store_root: &Path,
    expected_owner_uid: u32,
) -> Result<(ExecutableSourcePair, PackageProvenanceRecord), HandoffCoordinatorError> {
    if !valid_profile_bin_path(profile_bin) {
        return Err(HandoffCoordinatorError::InvalidInstalledPair);
    }
    let daemon = resolve_nix_profile_executable(
        &profile_bin.join("splinterd"),
        "splinterd",
        store_root,
        expected_owner_uid,
    )?;
    let client = resolve_nix_profile_executable(
        &profile_bin.join("splinterm"),
        "splinterm",
        store_root,
        expected_owner_uid,
    )?;
    if daemon.parent() != client.parent() {
        return Err(HandoffCoordinatorError::InvalidInstalledPair);
    }
    let source = ExecutableSourcePair::new(daemon.clone(), client)?;
    let record_path = if store_root == Path::new(NIX_STORE_ROOT) {
        package_provenance_path(&daemon)?
    } else {
        daemon
            .parent()
            .and_then(Path::parent)
            .ok_or(HandoffCoordinatorError::InvalidInstalledPair)?
            .join(crate::package_provenance::PACKAGE_PROVENANCE_RELATIVE_PATH)
    };
    let record = load_installed_record(&record_path, expected_owner_uid)?;
    Ok((source, record))
}

fn resolve_nix_profile_executable(
    link_path: &Path,
    expected_name: &str,
    store_root: &Path,
    expected_owner_uid: u32,
) -> Result<PathBuf, HandoffCoordinatorError> {
    let fd = openat2(
        CWD,
        link_path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::empty(),
    )
    .map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::OpenSource {
            path: link_path.to_path_buf(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    let stat = fstat(&fd).map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::InspectSource {
            path: link_path.to_path_buf(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || stat.st_mode & 0o111 == 0
        || stat.st_uid != expected_owner_uid
        || stat.st_mode & 0o022 != 0
    {
        return Err(HandoffCoordinatorError::Snapshot(
            ExecutableSnapshotError::InvalidAuthority {
                path: link_path.to_path_buf(),
            },
        ));
    }
    let resolved =
        fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).map_err(|source| {
            HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::InspectSource {
                path: link_path.to_path_buf(),
                source,
            })
        })?;
    let relative = resolved
        .strip_prefix(store_root)
        .map_err(|_| HandoffCoordinatorError::InvalidInstalledPair)?;
    let components: Vec<&OsStr> = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err(HandoffCoordinatorError::InvalidInstalledPair),
        })
        .collect::<Result<_, _>>()?;
    if components.len() != 3
        || components[1] != OsStr::new("bin")
        || components[2] != OsStr::new(expected_name)
    {
        return Err(HandoffCoordinatorError::InvalidInstalledPair);
    }
    // Reopen the resolved store path with NO_SYMLINKS and require identical
    // device/inode to rule out race or symlink indirection inside the store.
    let direct = openat2(
        CWD,
        &resolved,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::OpenSource {
            path: resolved.clone(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    let direct_stat = fstat(&direct).map_err(|errno| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::InspectSource {
            path: resolved.clone(),
            source: io::Error::from_raw_os_error(errno.raw_os_error()),
        })
    })?;
    if direct_stat.st_dev != stat.st_dev || direct_stat.st_ino != stat.st_ino {
        return Err(HandoffCoordinatorError::Snapshot(
            ExecutableSnapshotError::SourceChanged(resolved),
        ));
    }
    // Store output directory itself must be owned by `expected_owner_uid` and
    // not group/world writable.
    let output_dir = store_root.join(components[0]);
    let output_meta = fs::symlink_metadata(&output_dir).map_err(|source| {
        HandoffCoordinatorError::Snapshot(ExecutableSnapshotError::InspectSource {
            path: output_dir.clone(),
            source,
        })
    })?;
    if !output_meta.is_dir()
        || output_meta.uid() != expected_owner_uid
        || output_meta.mode() & 0o022 != 0
    {
        return Err(HandoffCoordinatorError::Snapshot(
            ExecutableSnapshotError::InvalidAuthority { path: output_dir },
        ));
    }
    Ok(resolved)
}

fn installed_source_pair(daemon: &Path) -> Result<ExecutableSourcePair, HandoffCoordinatorError> {
    if daemon.file_name().and_then(|name| name.to_str()) != Some("splinterd") {
        return Err(HandoffCoordinatorError::InvalidInstalledPair);
    }
    let client = daemon
        .parent()
        .ok_or(HandoffCoordinatorError::InvalidInstalledPair)?
        .join("splinterm");
    ExecutableSourcePair::new(PathBuf::from(daemon), client).map_err(Into::into)
}

fn prepare_with_preflight(
    executables: RetainedRollbackExecutables,
    record: &PackageProvenanceRecord,
    preflight: impl FnOnce(&SealedExecutablePair) -> Result<ExecutablePairPreflight, PreflightError>,
) -> Result<RollbackHandoffAuthority, HandoffCoordinatorError> {
    let preflight = preflight(executables.pair())?;
    let provenance = record.verify_pair(executables.pair(), preflight)?;
    Ok(RollbackHandoffAuthority {
        executables,
        preflight,
        provenance,
        lifecycle: HandoffLifecycle::old_running(),
    })
}

/// Serializes unit tests that hold the process-global handoff guard.
#[cfg(test)]
pub(crate) static PROCESS_GUARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write as _,
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use sha2::{Digest, Sha256};

    use crate::{
        handoff_compatibility::{
            BuildVersion, ExecutablePairBinding, HandoffCapabilities, VersionRange,
        },
        package_provenance::{BuildProvenanceKind, derive_pair_build_identity},
    };

    use super::*;

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);
    const COMMIT: &str = "1234567890abcdef1234567890abcdef12345678";
    const VERSION: &str = "0.2.3-beta1";
    const FORWARD_COMMIT: &str = "abcdef1234567890abcdef1234567890abcdef12";
    const FORWARD_VERSION: &str = "0.2.4";

    struct Fixture {
        directory: PathBuf,
        source: ExecutableSourcePair,
        record: PackageProvenanceRecord,
        capabilities: HandoffCapabilities,
    }

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "splinterd-rollback-authority-{}-{unique}-{sequence}",
                std::process::id()
            ));
            let pair_directory = directory.join("pair");
            fs::create_dir_all(&pair_directory).unwrap();
            let daemon = pair_directory.join("splinterd");
            let client = pair_directory.join("splinterm");
            fs::write(&daemon, format!("daemon-{sequence}")).unwrap();
            fs::write(&client, format!("client-{sequence}")).unwrap();
            for path in [&daemon, &client] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let source = ExecutableSourcePair::new(daemon, client).unwrap();
            let capabilities = capabilities();
            let record = write_record(
                &directory.join("package-provenance.json"),
                &source,
                COMMIT,
                VERSION,
                capabilities,
            );
            Self {
                directory,
                source,
                record,
                capabilities,
            }
        }

        fn authority(&self) -> RollbackHandoffAuthority {
            prepare_with_preflight(self.retained(), &self.record, |pair| Ok(self.report(pair)))
                .unwrap()
        }

        /// Replaces the running pair in place, as a package upgrade does, and
        /// returns the new pair's record.
        fn install(
            &self,
            images: (&[u8], &[u8]),
            commit: &str,
            version: &str,
        ) -> PackageProvenanceRecord {
            fs::write(self.source.daemon(), images.0).unwrap();
            fs::write(self.source.client(), images.1).unwrap();
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            write_record(
                &self
                    .directory
                    .join(format!("forward-provenance-{sequence}.json")),
                &self.source,
                commit,
                version,
                self.capabilities,
            )
        }

        fn forward_report(&self, pair: &SealedExecutablePair) -> ExecutablePairPreflight {
            ExecutablePairPreflight {
                pair_build_identity: derive_pair_build_identity(
                    FORWARD_COMMIT,
                    BuildProvenanceKind::LocalCommittedHead,
                    FORWARD_VERSION,
                    self.capabilities,
                )
                .unwrap(),
                pair_build_version: BuildVersion::new(0, 2, 4),
                capabilities: self.capabilities,
                snapshots: ExecutablePairBinding::from_snapshots(pair),
            }
        }

        fn retained(&self) -> RetainedRollbackExecutables {
            RetainedRollbackExecutables::capture_declared_for_test(
                &self.source,
                ExecutableSnapshotPolicy {
                    expected_owner_uid: rustix::process::geteuid().as_raw(),
                },
            )
            .unwrap()
        }

        fn report(&self, pair: &SealedExecutablePair) -> ExecutablePairPreflight {
            ExecutablePairPreflight {
                pair_build_identity: derive_pair_build_identity(
                    COMMIT,
                    BuildProvenanceKind::LocalCommittedHead,
                    VERSION,
                    self.capabilities,
                )
                .unwrap(),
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
            private_protocol: exact(37),
            handoff_protocol: exact(1),
            terminal_checkpoint: exact(1),
            descriptor_manifest: exact(1),
        }
    }

    fn policy() -> ExecutableSnapshotPolicy {
        ExecutableSnapshotPolicy {
            expected_owner_uid: rustix::process::geteuid().as_raw(),
        }
    }

    /// Writes and loads a package record for the pair's current images.
    fn write_record(
        path: &Path,
        source: &ExecutableSourcePair,
        commit: &str,
        version: &str,
        capabilities: HandoffCapabilities,
    ) -> PackageProvenanceRecord {
        let identity = derive_pair_build_identity(
            commit,
            BuildProvenanceKind::LocalCommittedHead,
            version,
            capabilities,
        )
        .unwrap();
        let digest = |path: &Path| hex(Sha256::digest(fs::read(path).unwrap()).into());
        let record_json = serde_json::json!({
            "schema": 1,
            "package": "splinterm",
            "architecture": std::env::consts::ARCH,
            "provenance": "local-committed-head",
            "source_commit": commit,
            "build_version": version,
            "pair_build_identity": hex(identity.as_bytes()),
            "daemon_sha256": digest(source.daemon()),
            "client_sha256": digest(source.client()),
        });
        fs::write(path, serde_json::to_vec(&record_json).unwrap()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        PackageProvenanceRecord::load(path, rustix::process::geteuid().as_raw()).unwrap()
    }

    fn hex(bytes: [u8; 32]) -> String {
        bytes
            .iter()
            .fold(String::with_capacity(64), |mut output, byte| {
                write!(output, "{byte:02x}").unwrap();
                output
            })
    }

    #[test]
    fn retains_one_exact_verified_running_generation() {
        let fixture = Fixture::new();
        let authority = prepare_with_preflight(fixture.retained(), &fixture.record, |pair| {
            Ok(fixture.report(pair))
        })
        .unwrap();

        assert_eq!(
            authority.preflight().snapshots,
            ExecutablePairBinding::from_snapshots(authority.pair())
        );
        assert_eq!(authority.provenance().source_commit, COMMIT);
        assert_eq!(
            authority.running_generation().build_identity,
            authority.preflight().pair_build_identity
        );
    }

    #[test]
    fn preflight_failure_releases_partial_authority() {
        let fixture = Fixture::new();
        assert!(matches!(
            prepare_with_preflight(fixture.retained(), &fixture.record, |_| {
                Err(PreflightError::InvalidFrame)
            }),
            Err(HandoffCoordinatorError::Preflight(
                PreflightError::InvalidFrame
            ))
        ));
    }

    #[test]
    fn provenance_mismatch_releases_partial_authority() {
        let fixture = Fixture::new();
        assert!(matches!(
            prepare_with_preflight(fixture.retained(), &fixture.record, |pair| {
                let mut report = fixture.report(pair);
                report.pair_build_version.patch += 1;
                Ok(report)
            }),
            Err(HandoffCoordinatorError::Provenance(
                PackageProvenanceError::BuildMismatch
            ))
        ));
    }

    #[test]
    fn forward_preparation_binds_the_installed_upgrade_beside_the_shared_rollback_pair() {
        let fixture = Fixture::new();
        let authority = fixture.authority();
        let record = fixture.install(
            (b"forward-daemon", b"forward-client"),
            FORWARD_COMMIT,
            FORWARD_VERSION,
        );
        let forward = authority
            .prepare_forward(&fixture.source, &record, policy(), |pair| {
                Ok(fixture.forward_report(pair))
            })
            .unwrap();

        assert_eq!(forward.provenance().source_commit, FORWARD_COMMIT);
        assert_eq!(
            forward.preflight().snapshots,
            ExecutablePairBinding::from_snapshots(forward.snapshots().forward())
        );
        assert_eq!(
            forward.snapshots().forward().daemon().source().sha256,
            <[u8; 32]>::from(Sha256::digest(b"forward-daemon"))
        );
        // The shared rollback pair is the exact pair startup preflighted.
        assert_eq!(
            ExecutablePairBinding::from_snapshots(forward.snapshots().rollback()),
            authority.preflight().snapshots
        );
        let negotiated = forward.negotiated();
        assert_eq!(
            negotiated.forward_build_identity,
            forward.preflight().pair_build_identity
        );
        assert_eq!(
            negotiated.rollback_build_identity,
            authority.running_generation().build_identity
        );
    }

    #[test]
    fn a_failed_forward_attempt_keeps_rollback_authority_for_the_next() {
        let fixture = Fixture::new();
        let authority = fixture.authority();
        let rollback = authority.preflight().snapshots;
        let forward_report =
            |pair: &SealedExecutablePair| Ok::<_, PreflightError>(fixture.forward_report(pair));

        // A record describing other images than the installed pair.
        let record = fixture.install(
            (b"forward-daemon", b"forward-client"),
            FORWARD_COMMIT,
            FORWARD_VERSION,
        );
        fs::write(fixture.source.daemon(), b"substituted-daemon").unwrap();
        assert!(matches!(
            authority.prepare_forward(&fixture.source, &record, policy(), forward_report),
            Err(HandoffCoordinatorError::Provenance(
                PackageProvenanceError::ExecutableMismatch
            ))
        ));
        // A sealed preflight failure.
        let record = fixture.install(
            (b"forward-daemon", b"forward-client"),
            FORWARD_COMMIT,
            FORWARD_VERSION,
        );
        assert!(matches!(
            authority.prepare_forward(&fixture.source, &record, policy(), |_| {
                Err(PreflightError::Timeout)
            }),
            Err(HandoffCoordinatorError::Preflight(PreflightError::Timeout))
        ));
        // A forward client missing mid-upgrade.
        let displaced = fixture.source.client().with_file_name("displaced");
        fs::rename(fixture.source.client(), &displaced).unwrap();
        assert!(matches!(
            authority.prepare_forward(&fixture.source, &record, policy(), forward_report),
            Err(HandoffCoordinatorError::Snapshot(
                ExecutableSnapshotError::OpenSource { .. }
            ))
        ));
        fs::rename(&displaced, fixture.source.client()).unwrap();

        // The next attempt succeeds with the same rollback authority, twice.
        for _ in 0..2 {
            let forward = authority
                .prepare_forward(&fixture.source, &record, policy(), forward_report)
                .unwrap();
            assert_eq!(
                ExecutablePairBinding::from_snapshots(forward.snapshots().rollback()),
                rollback
            );
        }
        assert_eq!(
            ExecutablePairBinding::from_snapshots(authority.pair()),
            rollback
        );
    }

    #[test]
    fn the_running_build_installed_again_is_no_upgrade() {
        let fixture = Fixture::new();
        let authority = fixture.authority();
        // The untouched pair is refused before any preflight child runs.
        assert!(matches!(
            authority.prepare_forward(&fixture.source, &fixture.record, policy(), |_| {
                panic!("no preflight runs for the running images")
            }),
            Err(HandoffCoordinatorError::NoInstalledUpgrade)
        ));
        // Different images of the same authenticated build are refused too.
        let record = fixture.install((b"rebuilt-daemon", b"rebuilt-client"), COMMIT, VERSION);
        assert!(matches!(
            authority.prepare_forward(&fixture.source, &record, policy(), |pair| {
                Ok(fixture.report(pair))
            }),
            Err(HandoffCoordinatorError::NoInstalledUpgrade)
        ));
    }

    #[test]
    fn a_missing_installed_record_is_named_as_such() {
        let fixture = Fixture::new();
        assert!(matches!(
            load_installed_record(
                &fixture.directory.join("absent-provenance.json"),
                rustix::process::geteuid().as_raw(),
            ),
            Err(HandoffCoordinatorError::NoInstalledPackageRecord)
        ));
        assert!(
            load_installed_record(
                &fixture.directory.join("package-provenance.json"),
                rustix::process::geteuid().as_raw(),
            )
            .is_ok()
        );
    }

    #[test]
    fn installed_pair_requires_exact_daemon_name() {
        assert!(matches!(
            installed_source_pair(Path::new("/usr/bin/not-splinterd")),
            Err(HandoffCoordinatorError::InvalidInstalledPair)
        ));
        let pair = installed_source_pair(Path::new("/usr/bin/splinterd")).unwrap();
        assert_eq!(pair.daemon(), Path::new("/usr/bin/splinterd"));
        assert_eq!(pair.client(), Path::new("/usr/bin/splinterm"));
    }

    #[test]
    fn lifecycle_rejects_skips_and_rollback_after_commit() {
        let mut old = HandoffLifecycle::old_running();
        assert!(matches!(
            old.transition(HandoffPhase::RuntimeStopped),
            Err(HandoffCoordinatorError::InvalidPhaseTransition)
        ));
        for phase in [
            HandoffPhase::Preparing,
            HandoffPhase::Quiescing,
            HandoffPhase::RuntimeStopped,
            HandoffPhase::InheritancePrepared,
        ] {
            old.transition(phase).unwrap();
        }
        for skipped in [
            HandoffPhase::CandidateClaimed,
            HandoffPhase::AdoptionStaged,
            HandoffPhase::Committed,
        ] {
            assert!(matches!(
                old.transition(skipped),
                Err(HandoffCoordinatorError::InvalidPhaseTransition)
            ));
        }
        assert_eq!(old.phase(), HandoffPhase::InheritancePrepared);
        old.transition(HandoffPhase::OldRunning).unwrap();

        let mut candidate = HandoffLifecycle::candidate_claimed(ManifestKind::Forward);
        assert!(matches!(
            candidate.transition(HandoffPhase::Committed),
            Err(HandoffCoordinatorError::InvalidPhaseTransition)
        ));
        candidate.transition(HandoffPhase::AdoptionStaged).unwrap();
        candidate.transition(HandoffPhase::Committed).unwrap();
        assert!(matches!(
            candidate.transition(HandoffPhase::RollingBack),
            Err(HandoffCoordinatorError::InvalidPhaseTransition)
        ));
        candidate.transition(HandoffPhase::Published).unwrap();
        candidate.transition(HandoffPhase::Failed).unwrap();
        assert!(matches!(
            candidate.transition(HandoffPhase::OldRunning),
            Err(HandoffCoordinatorError::InvalidPhaseTransition)
        ));

        let mut rolling_back = HandoffLifecycle::candidate_claimed(ManifestKind::Forward);
        rolling_back.transition(HandoffPhase::RollingBack).unwrap();
        assert!(matches!(
            rolling_back.transition(HandoffPhase::AdoptionStaged),
            Err(HandoffCoordinatorError::InvalidPhaseTransition)
        ));
    }

    /// Plan 0061 M3.11: a rollback generation has no rollback edge from
    /// either pre-commit phase, and nothing rolls back once committed.
    #[test]
    fn only_a_forward_candidate_has_a_rollback_edge() {
        for staged in [false, true] {
            let mut forward = HandoffLifecycle::candidate_claimed(ManifestKind::Forward);
            let mut rollback = HandoffLifecycle::candidate_claimed(ManifestKind::Rollback);
            if staged {
                forward.transition(HandoffPhase::AdoptionStaged).unwrap();
                rollback.transition(HandoffPhase::AdoptionStaged).unwrap();
            }
            assert!(matches!(
                rollback.transition(HandoffPhase::RollingBack),
                Err(HandoffCoordinatorError::InvalidPhaseTransition)
            ));
            assert_eq!(rollback.refuse_before_commit(), HandoffPhase::Failed);
            assert_eq!(forward.refuse_before_commit(), HandoffPhase::RollingBack);
            // Taking the edge again changes nothing.
            assert_eq!(rollback.refuse_before_commit(), HandoffPhase::Failed);
            assert_eq!(forward.refuse_before_commit(), HandoffPhase::RollingBack);
        }
        for kind in [ManifestKind::Forward, ManifestKind::Rollback] {
            let mut committed = HandoffLifecycle::candidate_claimed(kind);
            committed.transition(HandoffPhase::AdoptionStaged).unwrap();
            committed.transition(HandoffPhase::Committed).unwrap();
            assert!(matches!(
                committed.transition(HandoffPhase::RollingBack),
                Err(HandoffCoordinatorError::InvalidPhaseTransition)
            ));
            // The pre-commit failure edge does not exist after commit.
            assert_eq!(committed.refuse_before_commit(), HandoffPhase::Committed);
            committed.transition(HandoffPhase::Published).unwrap();
            assert!(matches!(
                committed.transition(HandoffPhase::RollingBack),
                Err(HandoffCoordinatorError::InvalidPhaseTransition)
            ));
        }
    }

    #[test]
    fn process_guard_requires_one_thread_and_one_owner() {
        let _serial = PROCESS_GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(matches!(
            HandoffProcessGuard::acquire_with(|| Ok(2)),
            Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed: 2 })
        ));
        assert!(matches!(
            HandoffProcessGuard::acquire_with(|| Err(io::Error::other("procfs"))),
            Err(HandoffCoordinatorError::InspectProcessThreads(_))
        ));
        let guard = HandoffProcessGuard::acquire_with(|| Ok(1)).unwrap();
        assert!(matches!(
            HandoffProcessGuard::acquire_with(|| Ok(1)),
            Err(HandoffCoordinatorError::ProcessGuardActive)
        ));
        drop(guard);

        let reacquired = HandoffProcessGuard::acquire_with(|| Ok(1)).unwrap();
        drop(reacquired);
    }

    #[test]
    fn process_guard_retries_until_exiting_threads_are_gone() {
        let _serial = PROCESS_GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut observations = vec![1, 2, 3];
        let guard = HandoffProcessGuard::acquire_until_with(
            Instant::now() + Duration::from_secs(5),
            || Ok(observations.pop().expect("no observation after success")),
        )
        .unwrap();
        assert_eq!(observations, Vec::<usize>::new());
        assert!(matches!(
            HandoffProcessGuard::acquire_with(|| Ok(1)),
            Err(HandoffCoordinatorError::ProcessGuardActive)
        ));
        drop(guard);
    }

    #[test]
    fn process_guard_retry_times_out_with_the_last_observation() {
        let _serial = PROCESS_GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started = Instant::now();
        let mut calls = 0_usize;
        let result =
            HandoffProcessGuard::acquire_until_with(started + Duration::from_millis(30), || {
                calls += 1;
                Ok(1 + calls)
            });
        let Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed }) = result else {
            panic!("expected a retry timeout, got {result:?}");
        };
        assert!(calls >= 2, "retried only {calls} times");
        assert_eq!(observed, 1 + calls);
        assert!(started.elapsed() >= Duration::from_millis(30));
        // A timeout leaves the guard free.
        drop(HandoffProcessGuard::acquire_with(|| Ok(1)).unwrap());

        // A passed deadline still observes exactly once.
        let mut calls = 0_usize;
        let passed = Instant::now();
        assert!(matches!(
            HandoffProcessGuard::acquire_until_with(passed, || {
                calls += 1;
                Ok(2)
            }),
            Err(HandoffCoordinatorError::ProcessNotSingleThreaded { observed: 2 })
        ));
        assert_eq!(calls, 1);
        drop(HandoffProcessGuard::acquire_until_with(passed, || Ok(1)).unwrap());
    }

    #[test]
    fn process_guard_retry_does_not_wait_out_a_guard_or_procfs_failure() {
        let _serial = PROCESS_GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + Duration::from_secs(5);
        let guard = HandoffProcessGuard::acquire_with(|| Ok(1)).unwrap();
        let mut calls = 0_usize;
        assert!(matches!(
            HandoffProcessGuard::acquire_until_with(deadline, || {
                calls += 1;
                Ok(1)
            }),
            Err(HandoffCoordinatorError::ProcessGuardActive)
        ));
        assert_eq!(calls, 0);
        drop(guard);

        assert!(matches!(
            HandoffProcessGuard::acquire_until_with(deadline, || {
                calls += 1;
                Err(io::Error::other("procfs"))
            }),
            Err(HandoffCoordinatorError::InspectProcessThreads(_))
        ));
        assert_eq!(calls, 1);
        assert!(Instant::now() < deadline);
        drop(HandoffProcessGuard::acquire_with(|| Ok(1)).unwrap());
    }

    #[test]
    fn development_daemon_has_no_packaged_authority() {
        // Test binaries run from the build tree, outside every packaged prefix.
        assert!(matches!(
            RollbackHandoffAuthority::prepare_installed(),
            Err(HandoffCoordinatorError::NotPackaged)
        ));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "exercises Nix profile positive resolution and every negative security boundary in one fixture"
    )]
    fn nix_profile_resolution_selects_new_store_output_and_rejects_unsafe_profiles() {
        use std::os::unix::fs::symlink;

        let owner = rustix::process::geteuid().as_raw();
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "splinterd-nix-profile-resolution-{}-{sequence}",
            std::process::id()
        ));
        let store = root.join("nix/store");
        let old_out = store.join("00000000000000000000000000000000-splinterm-0.3.0");
        let new_out = store.join("11111111111111111111111111111111-splinterm-0.4.0");
        let outside = root.join("outside");
        let profile_bin = root.join("profile/bin");
        fs::create_dir_all(old_out.join("bin")).unwrap();
        fs::create_dir_all(old_out.join("share/splinterm")).unwrap();
        fs::create_dir_all(new_out.join("bin")).unwrap();
        fs::create_dir_all(new_out.join("share/splinterm")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&profile_bin).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o1775)).unwrap();

        let write_exec = |dir: &Path, name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let old_daemon = write_exec(&old_out.join("bin"), "splinterd", b"old-daemon");
        let old_client = write_exec(&old_out.join("bin"), "splinterm", b"old-client");
        let new_daemon = write_exec(&new_out.join("bin"), "splinterd", b"new-daemon");
        let new_client = write_exec(&new_out.join("bin"), "splinterm", b"new-client");
        let outside_daemon = write_exec(&outside, "splinterd", b"outside-daemon");

        let old_source = ExecutableSourcePair::new(old_daemon.clone(), old_client.clone()).unwrap();
        let new_source = ExecutableSourcePair::new(new_daemon.clone(), new_client.clone()).unwrap();
        let caps = capabilities();
        let _old_record = write_record(
            &old_out.join("share/splinterm/package-provenance-v1.json"),
            &old_source,
            COMMIT,
            VERSION,
            caps,
        );
        let _new_record = write_record(
            &new_out.join("share/splinterm/package-provenance-v1.json"),
            &new_source,
            FORWARD_COMMIT,
            FORWARD_VERSION,
            caps,
        );

        let running_retained = RetainedRollbackExecutables::capture_declared_for_test(
            &old_source,
            ExecutableSnapshotPolicy {
                expected_owner_uid: owner,
            },
        )
        .unwrap();
        let running_pair = running_retained.pair();

        // A new profile's client must use the old sibling to initiate,
        // and the adopted daemon's sibling to confirm. Identical bytes at
        // another inode without seals are never treated as the running file.
        let old_profile = root.join("system-1-link");
        symlink(&old_out, &old_profile).unwrap();
        symlink(&new_out, root.join("system-2-link")).unwrap();
        symlink(&outside, root.join("unrelated-3-link")).unwrap();
        let bins: Vec<_> = profile_generations(&root, "system")
            .into_iter()
            .map(|dir| dir.join("bin"))
            .collect();
        assert_eq!(bins.len(), 2);
        let select = |daemon: &Path| {
            client_for_peer(
                &fs::File::open(daemon).unwrap(),
                &bins,
                &store,
                owner,
                PeerImage::Daemon,
            )
        };
        assert_eq!(select(&old_daemon), Some(old_client.clone()));
        assert_eq!(select(&new_daemon), Some(new_client.clone()));
        let copy = write_exec(&outside, "copy", b"old-daemon");
        assert_eq!(select(&copy), None);
        let sealed = fs::File::from(
            running_pair
                .daemon()
                .descriptor()
                .try_clone_to_owned()
                .unwrap(),
        );
        assert_eq!(
            client_for_peer(&sealed, &bins, &store, owner, PeerImage::Daemon),
            Some(old_client.clone())
        );
        assert_eq!(
            client_for_peer(&sealed, &bins[..1], &store, owner, PeerImage::Daemon),
            None
        );
        let sealed_client = fs::File::from(
            running_pair
                .client()
                .descriptor()
                .try_clone_to_owned()
                .unwrap(),
        );
        assert_eq!(
            client_for_peer(&sealed_client, &bins, &store, owner, PeerImage::Client),
            Some(old_client.clone())
        );
        assert_eq!(
            client_for_peer(&sealed_client, &bins, &store, owner, PeerImage::Daemon),
            None
        );

        // 1. Profile pointing at the running store output reports NoInstalledUpgrade.
        symlink(&old_daemon, profile_bin.join("splinterd")).unwrap();
        symlink(&old_client, profile_bin.join("splinterm")).unwrap();
        assert!(matches!(
            resolve_nix_forward_source_in(
                std::slice::from_ref(&profile_bin),
                &store,
                owner,
                running_pair,
            ),
            Err(HandoffCoordinatorError::NoInstalledUpgrade)
        ));

        // 2. Profile pointing at a new store output resolves the new pair + provenance.
        fs::remove_file(profile_bin.join("splinterd")).unwrap();
        fs::remove_file(profile_bin.join("splinterm")).unwrap();
        symlink(&new_daemon, profile_bin.join("splinterd")).unwrap();
        symlink(&new_client, profile_bin.join("splinterm")).unwrap();
        let (resolved_source, resolved_record) = resolve_nix_forward_source_in(
            std::slice::from_ref(&profile_bin),
            &store,
            owner,
            running_pair,
        )
        .unwrap();
        assert_eq!(resolved_source.daemon(), new_daemon.as_path());
        assert_eq!(resolved_source.client(), new_client.as_path());
        let _ = resolved_record;

        // 3. Mismatched store outputs (daemon in new, client in old) are rejected.
        fs::remove_file(profile_bin.join("splinterm")).unwrap();
        symlink(&old_client, profile_bin.join("splinterm")).unwrap();
        assert!(matches!(
            resolve_nix_forward_source_in(
                std::slice::from_ref(&profile_bin),
                &store,
                owner,
                running_pair,
            ),
            Err(HandoffCoordinatorError::InvalidInstalledPair)
        ));

        // 4. Symlink escaping the Nix store is rejected.
        fs::remove_file(profile_bin.join("splinterd")).unwrap();
        fs::remove_file(profile_bin.join("splinterm")).unwrap();
        symlink(&outside_daemon, profile_bin.join("splinterd")).unwrap();
        symlink(&new_client, profile_bin.join("splinterm")).unwrap();
        assert!(matches!(
            resolve_nix_forward_source_in(
                std::slice::from_ref(&profile_bin),
                &store,
                owner,
                running_pair,
            ),
            Err(HandoffCoordinatorError::InvalidInstalledPair)
        ));

        // 5. Group-writable store output directory is rejected.
        fs::remove_file(profile_bin.join("splinterd")).unwrap();
        symlink(&new_daemon, profile_bin.join("splinterd")).unwrap();
        fs::set_permissions(&new_out, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            resolve_nix_forward_source_in(
                std::slice::from_ref(&profile_bin),
                &store,
                owner,
                running_pair,
            ),
            Err(HandoffCoordinatorError::Snapshot(
                ExecutableSnapshotError::InvalidAuthority { .. }
            ))
        ));
        fs::set_permissions(&new_out, fs::Permissions::from_mode(0o755)).unwrap();

        let _ = fs::remove_dir_all(&root);
    }
}
