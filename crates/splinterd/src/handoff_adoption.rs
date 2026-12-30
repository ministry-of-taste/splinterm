//! Candidate-side runtime adoption for one daemon handoff (Plan 0061 M3.8).
//!
//! [`CandidateRuntimeStage::adopt`] runs every fallible adoption step after
//! staging and before the first post-checkpoint PTY read (Plan 0037
//! quiescence item 7):
//!
//! 1. the install prefix, taken only from the authenticated sealed manifest,
//!    re-resolved, and re-bound to the forward pair's recorded sources (a
//!    rollback reports a changed pair instead of refusing it);
//! 2. the durable Topology at the manifest's revision, with every carried
//!    Splint present in its Lair and Dojo at its carried incarnation;
//! 3. both inherited listeners re-checked as listening Unix stream sockets
//!    and registered with the serving runtime;
//! 4. every carried incarnation adopted before this generation allocates one;
//! 5. a fresh persistent-policy generation against the adopted Topology;
//! 6. every carried workload scope adopted on the blocking pool, and any
//!    provably empty Dojo slice left by Splints that all exited reclaimed;
//! 7. every live actor staged with its read gate closed.
//!
//! [`StagedAdoption::commit`] then starts the actors and cannot fail. It is
//! the irreversible adoption commit of Plan 0037 quiescence item 8: the first
//! PTY read happens in an actor it started.
//!
//! Until commit, every failure returns every owned part in an
//! [`AdoptionFailure`]: the inherited descriptors, each restored terminal,
//! and each adopted scope retained again. Nothing is killed and no scope is
//! stopped, so the rollback executor ([`crate::handoff_rollback`]) can exec
//! the rollback image with the same descriptors at the same numbers. A
//! refusal on a rollback generation's own adoption has no rollback edge: its
//! lifecycle ends failed, and the executor refuses it.
//!
//! # Exited children
//!
//! A child that exits between capture and adoption is carried, not refused
//! (Plan 0061 M3.7b review): staging accepts it unreaped
//! ([`splinterm_pty::LinuxPtyIdentity::verify_inherited_allowing_exit`]),
//! [`crate::LiveSplintRuntime::adopt_staged`] accepts it without reaping, and
//! its committed actor drains its last output, reaps it, and publishes its
//! exit like any other. Its workload scope is adopted when systemd still
//! holds it; otherwise it runs uncontained, which is harmless for a process
//! that is gone.
//!
//! # Workload scopes
//!
//! With a workload unit manager, scopes are adopted before commit (Plan 0061
//! D7), whether or not cgroups are required: a failed adoption of a process
//! that is still running fails the whole adoption, because continuing with it
//! uncounted would let its Dojo slice stop under it once its adopted siblings
//! release (the M3.8a sibling-kill rule). The one exception: with cgroups
//! optional, a running child whose scope and Dojo slice are both absent ran
//! uncontained in the old generation, has no slice that could stop under
//! it, and runs uncontained here too. Without a manager (development, or
//! a manager that could not connect while cgroups are optional), Splints run
//! uncontained. Required cgroups without a manager fail closed.
//!
//! A Dojo whose carried Splints all exited has no adopted scope, so this
//! generation does not count its slice, and every later launch there would
//! fail with `UnitExists`. Adoption stops such a slice only when
//! `GetUnitProcesses` proves it holds no process
//! ([`WorkloadUnitManager::reclaim_empty_dojo_slice`]); otherwise it leaves
//! it running and reports it. A failed reclaim never fails the adoption.

use std::{
    collections::{BTreeSet, HashSet},
    fs, io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixListener},
    },
    path::{Path, PathBuf},
};

use rustix::{
    fs::{SealFlags, fstat},
    io::fcntl_dupfd_cloexec,
    process::{Pid, WaitId, WaitIdOptions, waitid},
};
use splinterm_core::{DojoId, LairId, LayoutNode, SplintId, SplintState, Topology};
use splinterm_policy::policy::{self, PolicyGeneration, PolicyStore};
use splinterm_protocol::handoff_outcome::{HandoffOutcome, HandoffOutcomeKind};
use splinterm_pty::AdoptableLinuxPtySession;
use splinterm_terminal::Terminal;
use thiserror::Error;
use tokio::runtime::Handle;
use tracing::{info, warn};

#[cfg(feature = "integration-test")]
use crate::integration_test_seams::CandidateFaultPoint;
use crate::{
    LiveError, LiveSplintConfig, LiveSplintRuntime, ProcessExit, ProcessIncarnation,
    ProcessPlacement, StagedLiveSplint,
    candidate_bootstrap::{
        CandidateRuntimeStage, CandidateSplintStage, CandidateStagedAuthorities,
        CandidateWindowStage, require_unix_stream_listener,
    },
    cgroup::{
        ActiveWorkloadScope, DojoSliceReclaim, RetainedWorkloadScope, WorkloadUnitError,
        WorkloadUnitManager,
    },
    executable_snapshot::{
        ExecutableSnapshotIdentity, ExecutableSourceIdentity, RetainedRollbackExecutables,
    },
    handoff_coordinator::{HandoffLifecycle, HandoffPhase},
    handoff_descriptors::HandoffDescriptorSlot,
    handoff_manifest::{
        ExitDisposition, HandoffManifestV1, ManifestExcludedSplint, ManifestExecutableImage,
        ManifestExecutablePair, ManifestKind, ManifestSplint,
    },
    handoff_prepare::ListenerDescriptors,
    handoff_window_carry::{
        HANDOFF_WINDOW_RESUME_HOLD, HandoffWindowHold, WindowAnnouncement, announce_and_hold,
    },
    install_prefix::{CLIENT_EXECUTABLE, DAEMON_EXECUTABLE, InstallPrefix, InstallPrefixError},
    package_provenance::is_nix_store_bin_prefix,
};

/// The workload scope authority adoption needs, so tests can stand in for
/// systemd. [`WorkloadUnitManager`] is the daemon's implementation.
pub trait WorkloadScopeAdopter: Clone + Send + Sync + 'static {
    /// The counted scope a successful adoption yields.
    type Scope: ProcessPlacement;

    /// Takes ownership of a retained scope after checking systemd still
    /// holds its process there. Blocking: adoption calls it on the blocking
    /// pool.
    ///
    /// # Errors
    /// See [`WorkloadUnitManager::adopt_scope`].
    fn adopt_scope(
        &self,
        retained: &RetainedWorkloadScope,
    ) -> Result<Self::Scope, WorkloadUnitError>;

    /// Stops a leftover Dojo slice only when it provably holds no process.
    /// Blocking.
    ///
    /// # Errors
    /// See [`WorkloadUnitManager::reclaim_empty_dojo_slice`].
    fn reclaim_empty_dojo_slice(
        &self,
        dojo_id: DojoId,
    ) -> Result<DojoSliceReclaim, WorkloadUnitError>;

    /// Whether systemd has neither the retained scope nor its Dojo slice
    /// loaded. Blocking.
    ///
    /// # Errors
    /// See [`WorkloadUnitManager::retained_units_absent`].
    fn retained_units_absent(
        &self,
        retained: &RetainedWorkloadScope,
    ) -> Result<bool, WorkloadUnitError>;
}

impl WorkloadScopeAdopter for WorkloadUnitManager {
    type Scope = ActiveWorkloadScope;

    fn adopt_scope(
        &self,
        retained: &RetainedWorkloadScope,
    ) -> Result<ActiveWorkloadScope, WorkloadUnitError> {
        Self::adopt_scope(self, retained)
    }

    fn reclaim_empty_dojo_slice(
        &self,
        dojo_id: DojoId,
    ) -> Result<DojoSliceReclaim, WorkloadUnitError> {
        Self::reclaim_empty_dojo_slice(self, dojo_id)
    }

    fn retained_units_absent(
        &self,
        retained: &RetainedWorkloadScope,
    ) -> Result<bool, WorkloadUnitError> {
        Self::retained_units_absent(self, retained)
    }
}

/// Where an adopted Splint's process runs.
#[derive(Debug)]
pub enum AdoptedPlacement<S> {
    /// Its carried workload scope, now counted by this generation.
    Scope(S),
    /// No verified workload scope, but retaining the Splint's original launch
    /// Dojo slice for optional-cgroup environments.
    UncontainedWithLaunchDojo(DojoId),
    /// No workload scope: no manager, or a child that exited before systemd
    /// could confirm its scope.
    Uncontained,
}

impl<S: ProcessPlacement> ProcessPlacement for AdoptedPlacement<S> {
    fn workload_dojo_id(&self) -> Option<DojoId> {
        match self {
            Self::Scope(scope) => scope.workload_dojo_id(),
            Self::UncontainedWithLaunchDojo(dojo_id) => Some(*dojo_id),
            Self::Uncontained => None,
        }
    }

    fn has_verified_workload_scope(&self) -> bool {
        match self {
            Self::Scope(scope) => scope.has_verified_workload_scope(),
            Self::UncontainedWithLaunchDojo(_) | Self::Uncontained => false,
        }
    }

    fn release(self) {
        if let Self::Scope(scope) = self {
            scope.release();
        }
    }

    fn retain_for_handoff(self) {
        if let Self::Scope(scope) = self {
            scope.retain_for_handoff();
        }
    }
}

/// What the binary supplies besides the staged authority.
#[derive(Debug)]
pub struct AdoptionInputs<A> {
    /// The durable Topology the binary loaded from its metadata store.
    pub topology: Topology,
    /// The one workload unit manager of this process, if it connected.
    pub workload_units: Option<A>,
    /// Whether the daemon runs with `--require-workload-cgroups`.
    pub workload_cgroups_required: bool,
    /// The persistent policy file, as [`policy::configured_path`] names it.
    pub policy_path: Option<PathBuf>,
    /// The runtime configuration every adopted actor starts from: grace
    /// periods, budgets, and the incarnation environment. Adoption sets each
    /// Splint's geometry from its manifest record and its scrollback from
    /// its Topology launch metadata.
    pub live_config: LiveSplintConfig,
}

/// Why runtime adoption refused the staged authority.
#[derive(Debug, Error)]
pub enum AdoptionError {
    #[error("candidate adoption lifecycle is not staged")]
    UnexpectedPhase,
    #[error("the manifest's install prefix is invalid: {0}")]
    InstallPrefix(#[source] InstallPrefixError),
    #[error("the install prefix does not hold the forward pair the manifest recorded")]
    InstallPrefixMismatch,
    #[error(
        "the durable Topology is at revision {durable}, but the manifest recorded revision {manifest}"
    )]
    TopologyRevision { manifest: u64, durable: u64 },
    #[error("carried Splint {0} is missing from the durable Topology")]
    MissingSplint(SplintId),
    #[error("carried Splint {0} is in another Lair or Dojo in the durable Topology")]
    SplintPlacement(SplintId),
    #[error("carried Splint {0}'s incarnation does not match the durable Topology")]
    IncarnationMismatch(SplintId),
    #[error("carried Splint {0} is not recorded as running")]
    NotRunning(SplintId),
    #[error("incarnation {0} cannot be adopted: this generation already allocated one")]
    IncarnationAllocationStarted(u64),
    #[error("inherited {0:?} is not a listening Unix stream socket")]
    InvalidListener(HandoffDescriptorSlot),
    #[error("inherited {slot:?} cannot be registered with the serving runtime: {error}")]
    ListenerRegistration {
        slot: HandoffDescriptorSlot,
        #[source]
        error: io::Error,
    },
    #[error("workload cgroups are required, but no workload unit manager is available")]
    WorkloadCgroupsUnavailable,
    #[error(
        "carried Splint {splint_id}'s running process could not be adopted into its workload scope: {error}"
    )]
    WorkloadScope {
        splint_id: SplintId,
        #[source]
        error: Box<WorkloadUnitError>,
    },
    #[error("carried Splint {splint_id}'s live runtime could not be staged: {error}")]
    LiveRuntime {
        splint_id: SplintId,
        #[source]
        error: Box<LiveError>,
    },
    #[error("an adoption task failed: {0}")]
    TaskFailed(#[source] tokio::task::JoinError),
    #[error("the staged adoption was abandoned before commit")]
    Aborted,
    /// The adopting daemon could not build an input adoption needs (its
    /// signal streams, metadata store, or durable Topology), so adoption
    /// never ran.
    #[error("the adopting daemon could not start: {0}")]
    DaemonStartup(String),
    /// A test-only fault (Plan 0061 D9): see
    /// [`crate::integration_test_seams::CANDIDATE_FAULT_ENV`].
    #[cfg(feature = "integration-test")]
    #[error("injected candidate fault at {0}")]
    Injected(&'static str),
}

/// A refused adoption with every owned part, for cooperative rollback.
#[must_use = "a refused adoption owns every carried descriptor; recover it for rollback"]
pub struct AdoptionFailure {
    error: AdoptionError,
    recovery: Box<AdoptionRecovery>,
}

impl std::fmt::Debug for AdoptionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AdoptionFailure")
            .field("error", &self.error)
            .field("splints", &self.recovery.authorities.splints.len())
            .field("retained_scopes", &self.recovery.retained_scopes.len())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for AdoptionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "candidate runtime adoption failed: {}",
            self.error
        )
    }
}

impl std::error::Error for AdoptionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl AdoptionFailure {
    #[must_use]
    pub const fn error(&self) -> &AdoptionError {
        &self.error
    }

    /// Returns every owned part for the rollback executor.
    #[must_use]
    pub fn into_recovery(self) -> AdoptionRecovery {
        *self.recovery
    }
}

/// Everything a refused adoption owned, unchanged where it matters: the same
/// inherited descriptors at the same numbers, each restored terminal, each
/// child unreaped, and every scope this attempt adopted retained again so
/// that dropping this value stops nothing.
///
/// The lifecycle is rolling back for a forward candidate and failed for a
/// rollback generation, which has no rollback edge. Only a refusal before
/// commit ([`AdoptionFailure`], [`CandidateRuntimeStage::refuse`]) or
/// [`StagedAdoption::abort`] builds this value; [`StagedAdoption::commit`]
/// consumes the staged adoption and closes the rollback-only descriptors, so
/// no committed adoption can produce one. Dropping this value closes every
/// descriptor, which hangs up the carried terminals.
pub struct AdoptionRecovery {
    lifecycle: HandoffLifecycle,
    authorities: CandidateStagedAuthorities,
    retained_scopes: Vec<RetainedWorkloadScope>,
}

impl std::fmt::Debug for AdoptionRecovery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AdoptionRecovery")
            .field("phase", &self.lifecycle.phase())
            .field("splints", &self.authorities.splints.len())
            .field("retained_scopes", &self.retained_scopes.len())
            .finish_non_exhaustive()
    }
}

impl AdoptionRecovery {
    /// Number of carried Splints whose descriptors this recovery holds.
    #[must_use]
    pub fn splint_count(&self) -> usize {
        self.authorities.splints.len()
    }

    /// The scopes this attempt adopted and then retained again; their Dojo
    /// slices stay referenced in the manager that adopted them.
    #[must_use]
    pub fn retained_scopes(&self) -> &[RetainedWorkloadScope] {
        &self.retained_scopes
    }

    /// The handoff phase: rolling back, or failed for a rollback generation.
    pub(crate) const fn lifecycle_phase(&self) -> HandoffPhase {
        self.lifecycle.phase()
    }

    /// Moves the lifecycle and every owned part out for the rollback
    /// executor (`handoff_rollback`). The retained scopes need nothing: they
    /// are identities of scopes systemd keeps, which the rollback generation
    /// adopts again.
    pub(crate) fn into_rollback_parts(self) -> (HandoffLifecycle, CandidateStagedAuthorities) {
        (self.lifecycle, self.authorities)
    }
}

/// One adopted live Splint and the Topology place it occupies.
#[derive(Debug)]
pub struct AdoptedSplint {
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    pub splint_id: SplintId,
    pub incarnation: ProcessIncarnation,
    pub runtime: LiveSplintRuntime,
}

/// The committed adoption: everything the binary's daemon state needs.
///
/// Rollback is closed. The rollback snapshot pair and both manifest memfds
/// closed at commit. The forward client snapshot, verified against the
/// package record before commit, is handed out: a forward adoption pins it
/// for the daemon's lifetime and trusts a client executing exactly it, by
/// device and inode (AGENTS.md §4.4, the 2026-10-18 exception), and a
/// rollback adoption closes it.
#[derive(Debug)]
pub struct CommittedAdoption {
    pub handoff_id: [u8; 16],
    /// Whether this generation is the rollback image adopting a refused
    /// forward attempt's state.
    pub rollback: bool,
    pub source_daemon_generation: u64,
    /// The generation this daemon serves in `Hello`, from the authenticated
    /// manifest.
    pub daemon_generation: u64,
    pub install_prefix: InstallPrefix,
    /// The installed daemon file this image was snapshotted from, as the
    /// authenticated manifest records it: the adopted daemon's audit
    /// identity, since the running image is a memfd with no installed path.
    pub daemon_image: AdoptedDaemonImage,
    /// A rollback adoption found `<prefix>/splinterd` or `<prefix>/splinterm`
    /// no longer the forward pair recorded at preparation, and adopted
    /// anyway for continuity. Always `false` for a forward adoption, which
    /// refuses that case.
    pub install_pair_mismatch: bool,
    /// The durable Topology with every carried Splint running and every
    /// other Splint exited.
    pub topology: Topology,
    pub policy: PolicyStore,
    pub policy_generation: PolicyGeneration,
    /// Committed actors, in manifest order.
    pub splints: Vec<AdoptedSplint>,
    /// Both listeners, registered with the serving runtime before commit.
    /// Each owns a duplicate of its inherited descriptor; commit closed the
    /// inherited numbers themselves.
    pub listener: tokio::net::UnixListener,
    pub image_listener: tokio::net::UnixListener,
    /// The registered listeners' numbers, which the daemon holds for its
    /// life and a later handoff manifest names.
    pub handoff_listeners: ListenerDescriptors,
    /// The sealed forward client snapshot (see the type documentation).
    pub forward_client: OwnedFd,
    /// The adopted generation's sealed daemon/client rollback executables,
    /// retained across commit so chained live upgrades work without a restart.
    pub retained_rollback: Option<RetainedRollbackExecutables>,
    /// Carried Splints whose child had already exited when adoption staged
    /// them; each committed actor reaps it and publishes its exit.
    pub exited_before_adoption: Vec<SplintId>,
    /// Leftover Dojo slices reclaimed because they held no process.
    pub reclaimed_slices: Vec<DojoId>,
    /// Leftover Dojo slices left running because they still held a process,
    /// or because the reclaim request failed. Launches there fail until the
    /// slice empties.
    pub unreclaimed_slices: Vec<DojoId>,
    pub closed_unexpected: usize,
    /// The carried Windows this daemon sent its outcome and holds for their
    /// resume claims, with the controllers their old connections held at
    /// the fence, until [`HANDOFF_WINDOW_RESUME_HOLD`] passes (Plan 0061
    /// M3.13c). No controller is granted from them before a valid claim
    /// (M3.16).
    pub windows: HandoffWindowHold,
    /// What commit did with each carried Window.
    pub window_announcement: WindowAnnouncement,
    /// The Splints the previous generation excluded from capture; see
    /// [`Self::finalize_excluded_splints`].
    excluded_splints: Vec<ManifestExcludedSplint>,
    lifecycle: HandoffLifecycle,
}

impl CommittedAdoption {
    /// Always [`HandoffPhase::Committed`]; kept for diagnostics.
    #[must_use]
    pub fn committed(&self) -> bool {
        self.lifecycle.phase() == HandoffPhase::Committed
    }
}

/// The recorded source evidence of the daemon image an adoption runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdoptedDaemonImage {
    pub device: u64,
    pub inode: u64,
    pub sha256: [u8; 32],
}

impl CommittedAdoption {
    /// Reaps the child of each Splint the previous generation excluded from
    /// capture, by the PID its manifest records, and writes that Splint's
    /// real exit into [`Self::topology`] before anything publishes it.
    /// Returns each excluded Splint with the exit recorded for it.
    ///
    /// Call it right after commit and before
    /// [`Self::reap_uncarried_children`], which would otherwise consume
    /// these statuses as unknown children's.
    #[must_use]
    pub fn finalize_excluded_splints(&mut self) -> Vec<(SplintId, Option<ProcessExit>)> {
        finalize_excluded(&mut self.topology, &self.excluded_splints)
    }
}

/// Records each excluded Splint's exit: its reaped child's status, else the
/// status the previous generation's actor observed (it reaped the child
/// first), else nothing, which leaves the `Exited(0)` adoption already wrote
/// (or a status the durable Topology recorded): the child was reaped before
/// its status could be recorded, or is not this process's child. A record
/// whose incarnation is no longer the Topology's is left alone.
fn finalize_excluded(
    topology: &mut Topology,
    excluded: &[ManifestExcludedSplint],
) -> Vec<(SplintId, Option<ProcessExit>)> {
    excluded
        .iter()
        .map(|record| {
            let current = topology
                .find_splint(record.splint_id)
                .is_some_and(|splint| splint.last_incarnation == Some(record.incarnation));
            if !current {
                return (record.splint_id, None);
            }
            let exit = crate::handoff_exec::reap_exited_child(record.child_pid).or_else(|| {
                record.exit.map(|exit| ProcessExit {
                    code: exit.code,
                    signal: exit.signal,
                })
            });
            if let Some(exit) = exit {
                topology.set_splint_state(record.splint_id, SplintState::Exited(exit_code(exit)));
            }
            (record.splint_id, exit)
        })
        .collect()
}

/// The code a Topology records for a process exit: the exit code, or 128
/// plus the terminating signal, as the daemon records every other exit.
const fn exit_code(exit: ProcessExit) -> i32 {
    match (exit.code, exit.signal) {
        (Some(code), _) => code,
        (None, Some(signal)) => 128 + signal,
        (None, None) => 1,
    }
}

impl CommittedAdoption {
    /// Reaps every exited child of this process that is not a carried
    /// Splint, and returns each reaped PID with its exit.
    ///
    /// The old generation leaves the children of Splints it excluded from
    /// capture (their process had exited) unreaped, and exec keeps them as
    /// this same process's children (Plan 0061 M3.7b and M3.9 reviews).
    /// Carried Splints are never touched: each committed actor reaps its own
    /// child and publishes its exit. Call it once, before serving, while
    /// this generation has spawned nothing. Children that are still running
    /// are left alone.
    #[must_use]
    pub fn reap_uncarried_children(&self) -> Vec<(u32, ProcessExit)> {
        let carried = self
            .splints
            .iter()
            .map(|splint| splint.runtime.handle().child_pid())
            .collect::<HashSet<_>>();
        match child_pids() {
            Ok(children) => reap_exited_among(children, &carried),
            Err(error) => {
                warn!(%error, "cannot list this process's children; exited children the previous generation left stay unreaped");
                Vec::new()
            }
        }
    }
}

/// This process's children, from every thread's procfs `children` list:
/// children of a thread that ended were reparented to a surviving one, and
/// after exec every pre-exec child belongs to the thread that called it.
fn child_pids() -> io::Result<Vec<u32>> {
    child_pids_in(Path::new("/proc/self/task"))
}

/// [`child_pids`] over a task directory.
///
/// Threads come and go while the list is read: an idle Tokio blocking-pool
/// thread (adoption used several) exits after its keep-alive, and its
/// `children` file then fails with `ENOENT` or `ESRCH`. Its children were
/// already reparented to a surviving thread, so such a thread is skipped.
/// Only a task directory that cannot be read, or any other failure, gives up
/// the pass.
fn child_pids_in(tasks: &Path) -> io::Result<Vec<u32>> {
    let mut children = BTreeSet::new();
    for task in fs::read_dir(tasks)? {
        let listed = match fs::read_to_string(task?.path().join("children")) {
            Ok(listed) => listed,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        children.extend(
            listed
                .split_ascii_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok()),
        );
    }
    Ok(children.into_iter().collect())
}

/// Reaps each of `children` that is not `carried` and has exited.
fn reap_exited_among(
    children: impl IntoIterator<Item = u32>,
    carried: &HashSet<u32>,
) -> Vec<(u32, ProcessExit)> {
    children
        .into_iter()
        .filter(|pid| !carried.contains(pid))
        .filter_map(|pid| crate::handoff_exec::reap_exited_child(pid).map(|exit| (pid, exit)))
        .collect()
}

/// A Splint waiting for its live runtime stage. Its placement retains on drop.
struct PendingSplint<S: ProcessPlacement> {
    evidence: ManifestSplint,
    checkpoint_descriptor: OwnedFd,
    terminal: Terminal,
    pty: AdoptableLinuxPtySession,
    incarnation: Option<ProcessIncarnation>,
    scrollback_lines: Option<usize>,
    placement: RetainOnDrop<AdoptedPlacement<S>>,
}

impl<S: ProcessPlacement> PendingSplint<S> {
    fn new(stage: CandidateSplintStage) -> Self {
        Self {
            evidence: stage.evidence,
            checkpoint_descriptor: stage.checkpoint_descriptor,
            terminal: stage.terminal,
            pty: stage.pty,
            incarnation: None,
            scrollback_lines: None,
            placement: RetainOnDrop::new(AdoptedPlacement::Uncontained),
        }
    }

    /// Returns the staged owners, retaining any adopted scope.
    fn unwind(self) -> (CandidateSplintStage, bool) {
        let scoped = self.placement.release_retained();
        (
            CandidateSplintStage {
                evidence: self.evidence,
                terminal: self.terminal,
                pty: self.pty,
                checkpoint_descriptor: self.checkpoint_descriptor,
            },
            scoped,
        )
    }
}

/// A staged live Splint. Dropping it uncommitted aborts the stage and
/// retains its scope instead of letting the placement's `Drop` stop it.
struct StagedSplint<S: ProcessPlacement>(Option<StagedParts<S>>);

struct StagedParts<S: ProcessPlacement> {
    evidence: ManifestSplint,
    checkpoint_descriptor: OwnedFd,
    incarnation: ProcessIncarnation,
    staged: StagedLiveSplint<AdoptedPlacement<S>>,
}

impl<S: ProcessPlacement> StagedSplint<S> {
    fn unwind(mut self) -> Option<(CandidateSplintStage, bool)> {
        let parts = self.0.take()?;
        let inputs = parts.staged.abort();
        let scoped = matches!(inputs.placement, AdoptedPlacement::Scope(_));
        inputs.placement.retain_for_handoff();
        Some((
            CandidateSplintStage {
                evidence: parts.evidence,
                terminal: inputs.terminal,
                pty: inputs.session,
                checkpoint_descriptor: parts.checkpoint_descriptor,
            },
            scoped,
        ))
    }
}

impl<S: ProcessPlacement> Drop for StagedSplint<S> {
    fn drop(&mut self) {
        if let Some(parts) = self.0.take() {
            parts.staged.abort().placement.retain_for_handoff();
        }
    }
}

/// A placement that retains, rather than drops, when it goes out of scope
/// before adoption hands it to an actor.
pub(crate) struct RetainOnDrop<P: ProcessPlacement>(Option<P>);

impl<P: ProcessPlacement> RetainOnDrop<P> {
    pub(crate) const fn new(placement: P) -> Self {
        Self(Some(placement))
    }

    fn get(&self) -> Option<&P> {
        self.0.as_ref()
    }

    pub(crate) fn take(&mut self) -> Option<P> {
        self.0.take()
    }
}

impl<S: ProcessPlacement> RetainOnDrop<AdoptedPlacement<S>> {
    /// Hands the placement to its actor. Only `new` builds this value and
    /// only this consumes it, so the uncontained fallback is unreachable.
    fn into_inner(mut self) -> AdoptedPlacement<S> {
        self.take().unwrap_or(AdoptedPlacement::Uncontained)
    }

    /// Retains the placement now; returns whether it held a scope.
    fn release_retained(mut self) -> bool {
        let placement = self.take();
        let scoped = matches!(placement, Some(AdoptedPlacement::Scope(_)));
        if let Some(placement) = placement {
            placement.retain_for_handoff();
        }
        scoped
    }
}

impl<P: ProcessPlacement> Drop for RetainOnDrop<P> {
    fn drop(&mut self) {
        if let Some(placement) = self.0.take() {
            placement.retain_for_handoff();
        }
    }
}

/// Every carried Splint between staging and commit. Each element protects
/// its own placement, so no early return, panic, or cancellation stops a
/// scope.
struct AdoptionGuard<S: ProcessPlacement> {
    staged: Vec<StagedSplint<S>>,
    pending: Vec<PendingSplint<S>>,
}

impl<S: ProcessPlacement> AdoptionGuard<S> {
    /// Returns every Splint's owners, in manifest order, and the identities
    /// of the scopes retained again.
    fn unwind(self) -> (Vec<CandidateSplintStage>, Vec<RetainedWorkloadScope>) {
        let mut splints = Vec::with_capacity(self.staged.len() + self.pending.len());
        let mut retained = Vec::new();
        let unwound = self
            .staged
            .into_iter()
            .filter_map(StagedSplint::unwind)
            .chain(self.pending.into_iter().map(PendingSplint::unwind));
        for (stage, scoped) in unwound {
            if scoped {
                retained.push(retained_scope(&stage.evidence));
            }
            splints.push(stage);
        }
        (splints, retained)
    }
}

/// Every staged owner except the Splints, held across adoption.
struct AdoptionShell {
    lifecycle: HandoffLifecycle,
    manifest: HandoffManifestV1,
    counterpart_manifest: HandoffManifestV1,
    /// Every carried Window, live or exited, held until commit.
    windows: Vec<CandidateWindowStage>,
    listener: OwnedFd,
    image_listener: OwnedFd,
    current_manifest_descriptor: OwnedFd,
    counterpart_manifest_descriptor: OwnedFd,
    running_daemon: Option<OwnedFd>,
    forward_client: OwnedFd,
    rollback_daemon: OwnedFd,
    rollback_client: OwnedFd,
    closed_unexpected: usize,
}

impl AdoptionShell {
    /// Splits a staged candidate into the shell and its Splints.
    fn from_stage(stage: CandidateRuntimeStage) -> (Self, Vec<CandidateSplintStage>) {
        let (lifecycle, authorities) = stage.into_parts();
        let CandidateStagedAuthorities {
            manifest,
            counterpart_manifest,
            splints,
            windows,
            listener,
            image_listener,
            current_manifest_descriptor,
            counterpart_manifest_descriptor,
            running_daemon,
            forward_client,
            rollback_daemon,
            rollback_client,
            closed_unexpected,
        } = authorities;
        (
            Self {
                lifecycle,
                manifest,
                counterpart_manifest,
                windows,
                listener,
                image_listener,
                current_manifest_descriptor,
                counterpart_manifest_descriptor,
                running_daemon,
                forward_client,
                rollback_daemon,
                rollback_client,
                closed_unexpected,
            },
            splints,
        )
    }

    fn fail<S: ProcessPlacement>(
        self,
        error: AdoptionError,
        guard: AdoptionGuard<S>,
    ) -> AdoptionFailure {
        let (splints, retained_scopes) = guard.unwind();
        let mut lifecycle = self.lifecycle;
        // Rolling back for a forward candidate; failed for a rollback
        // generation, which has no rollback edge (Plan 0061 M3.11).
        lifecycle.refuse_before_commit();
        AdoptionFailure {
            error,
            recovery: Box::new(AdoptionRecovery {
                lifecycle,
                authorities: CandidateStagedAuthorities {
                    manifest: self.manifest,
                    counterpart_manifest: self.counterpart_manifest,
                    splints,
                    windows: self.windows,
                    listener: self.listener,
                    image_listener: self.image_listener,
                    current_manifest_descriptor: self.current_manifest_descriptor,
                    counterpart_manifest_descriptor: self.counterpart_manifest_descriptor,
                    running_daemon: self.running_daemon,
                    forward_client: self.forward_client,
                    rollback_daemon: self.rollback_daemon,
                    rollback_client: self.rollback_client,
                    closed_unexpected: self.closed_unexpected,
                },
                retained_scopes,
            }),
        }
    }
}

/// What the fallible steps produced besides the staged Splints.
struct Prepared {
    install_prefix: InstallPrefix,
    install_pair_mismatch: bool,
    listener: tokio::net::UnixListener,
    image_listener: tokio::net::UnixListener,
    topology: Topology,
    policy: PolicyStore,
    policy_generation: PolicyGeneration,
    reclaimed_slices: Vec<DojoId>,
    unreclaimed_slices: Vec<DojoId>,
}

/// Every adoption step completed; only [`Self::commit`] remains.
///
/// [`Self::abort`] returns every owned part instead. Dropping it uncommitted
/// retains every adopted scope, so nothing is stopped, but closes the carried
/// descriptors, which hangs up their terminals.
#[must_use = "a staged adoption must be committed or aborted"]
pub struct StagedAdoption<S: ProcessPlacement> {
    runtime: Handle,
    shell: AdoptionShell,
    splints: Vec<StagedSplint<S>>,
    prepared: Prepared,
    exited_before_adoption: Vec<SplintId>,
}

impl<S: ProcessPlacement> std::fmt::Debug for StagedAdoption<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StagedAdoption")
            .field("splints", &self.splints.len())
            .field(
                "daemon_generation",
                &self.shell.manifest.target_daemon_generation,
            )
            .finish_non_exhaustive()
    }
}

impl CandidateRuntimeStage {
    /// Refuses adoption before it starts, with every owned part, exactly as
    /// a refusal inside [`Self::adopt`] returns them: the daemon could not
    /// build an input adoption needs. The lifecycle moves to rolling back.
    pub fn refuse(self, error: AdoptionError) -> AdoptionFailure {
        let (shell, splints) = AdoptionShell::from_stage(self);
        // Nothing was adopted, so every placement is uncontained; the scope
        // type is only nominal.
        let guard = AdoptionGuard::<ActiveWorkloadScope> {
            staged: Vec::new(),
            pending: splints.into_iter().map(PendingSplint::new).collect(),
        };
        shell.fail(error, guard)
    }
}

impl CandidateRuntimeStage {
    /// Runs every fallible adoption step without reading any PTY, accepting
    /// a connection, or stopping anything; see the module documentation.
    ///
    /// Call it on the runtime that will serve: actors are staged with its
    /// I/O driver, and [`StagedAdoption::commit`] starts them on it.
    ///
    /// # Errors
    /// Returns the typed refusal with every owned part (see
    /// [`AdoptionRecovery`]) when any check, scope adoption, or actor stage
    /// fails.
    pub async fn adopt<A: WorkloadScopeAdopter>(
        self,
        inputs: AdoptionInputs<A>,
    ) -> Result<StagedAdoption<A::Scope>, AdoptionFailure> {
        let (shell, splints) = AdoptionShell::from_stage(self);
        let mut guard = AdoptionGuard {
            staged: Vec::with_capacity(splints.len()),
            pending: splints.into_iter().map(PendingSplint::new).collect(),
        };
        match prepare(&shell, &mut guard, inputs).await {
            Ok(prepared) => {
                let exited_before_adoption = guard
                    .staged
                    .iter()
                    .filter_map(|staged| staged.0.as_ref())
                    .filter(|parts| child_has_exited(parts.evidence.pty.child_pid))
                    .map(|parts| parts.evidence.splint_id)
                    .collect();
                Ok(StagedAdoption {
                    runtime: Handle::current(),
                    shell,
                    splints: std::mem::take(&mut guard.staged),
                    prepared,
                    exited_before_adoption,
                })
            }
            Err(error) => Err(shell.fail(error, guard)),
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the fallible adoption steps in order, with the test-only fault points between them"
)]
async fn prepare<A: WorkloadScopeAdopter>(
    shell: &AdoptionShell,
    guard: &mut AdoptionGuard<A::Scope>,
    inputs: AdoptionInputs<A>,
) -> Result<Prepared, AdoptionError> {
    let AdoptionInputs {
        mut topology,
        workload_units,
        workload_cgroups_required,
        policy_path,
        live_config,
    } = inputs;
    if shell.lifecycle.phase() != HandoffPhase::AdoptionStaged {
        return Err(AdoptionError::UnexpectedPhase);
    }
    let manifest = &shell.manifest;
    let (install_prefix, install_pair_mismatch) = verify_install_prefix(manifest)?;
    info!(
        prefix = %install_prefix.directory().display(),
        install_pair_mismatch,
        "handoff adoption: install prefix verified"
    );
    verify_topology(manifest, &topology)?;
    info!(
        revision = manifest.topology_revision,
        carried = manifest.splints.len(),
        "handoff adoption: durable Topology verified"
    );
    for (slot, listener) in [
        (HandoffDescriptorSlot::Listener, &shell.listener),
        (HandoffDescriptorSlot::ImageListener, &shell.image_listener),
    ] {
        verify_listener(slot, listener)?;
    }
    // Re-registration is fallible, so it happens here, before commit
    // (Plan 0037 quiescence items 7 and 9).
    let listener = register_listener(HandoffDescriptorSlot::Listener, &shell.listener)?;
    let image_listener =
        register_listener(HandoffDescriptorSlot::ImageListener, &shell.image_listener)?;
    #[cfg(feature = "integration-test")]
    injected(
        CandidateFaultPoint::ListenerRegistration,
        manifest,
        "listener registration",
    )?;
    info!("handoff adoption: inherited listeners registered");
    if workload_cgroups_required && workload_units.is_none() {
        return Err(AdoptionError::WorkloadCgroupsUnavailable);
    }
    let carried = manifest
        .splints
        .iter()
        .map(|splint| splint.splint_id)
        .collect::<HashSet<_>>();
    mark_adopted_states(&mut topology, &carried);
    reserve_recorded_incarnations(&topology);
    for pending in &mut guard.pending {
        let value = pending.evidence.incarnation;
        pending.incarnation = Some(
            adopt_carried_incarnation(value)
                .ok_or(AdoptionError::IncarnationAllocationStarted(value))?,
        );
        pending.scrollback_lines = topology
            .find_splint(pending.evidence.splint_id)
            .map(|splint| splint.launch.scrollback_lines);
    }
    info!(
        carried = guard.pending.len(),
        "handoff adoption: carried incarnations adopted"
    );
    let (policy, policy_generation) = reload_policy(policy_path, &topology).await?;
    info!(
        generation = policy_generation.id,
        rejected = policy_generation.diagnostic.is_some(),
        "handoff adoption: persistent policy reloaded"
    );
    #[cfg(feature = "integration-test")]
    injected(
        CandidateFaultPoint::ScopeAdoption,
        manifest,
        "scope adoption",
    )?;
    let (reclaimed_slices, unreclaimed_slices) = match workload_units {
        Some(adopter) => {
            adopt_scopes(&adopter, guard, workload_cgroups_required).await?;
            reclaim_leftover_slices(&adopter, guard, &manifest.excluded_splints).await?
        }
        None => (Vec::new(), Vec::new()),
    };
    info!(
        contained = guard
            .pending
            .iter()
            .filter(|pending| matches!(pending.placement.get(), Some(AdoptedPlacement::Scope(_))))
            .count(),
        reclaimed_slices = reclaimed_slices.len(),
        unreclaimed_slices = unreclaimed_slices.len(),
        "handoff adoption: workload scopes adopted"
    );
    // The fault stages the first actor only, so the refusal unwinds one
    // staged actor and the pending rest.
    #[cfg(feature = "integration-test")]
    if crate::integration_test_seams::candidate_fault(
        CandidateFaultPoint::ActorStaging,
        manifest.kind,
    ) && guard.pending.len() > 1
    {
        let rest = guard.pending.split_off(1);
        let staged = stage_actors(guard, &live_config);
        guard.pending.extend(rest);
        staged?;
        return Err(AdoptionError::Injected("actor staging"));
    }
    stage_actors(guard, &live_config)?;
    info!(
        staged = guard.staged.len(),
        "handoff adoption: live actors staged with closed read gates"
    );
    Ok(Prepared {
        install_prefix,
        install_pair_mismatch,
        listener,
        image_listener,
        topology,
        policy,
        policy_generation,
        reclaimed_slices,
        unreclaimed_slices,
    })
}

/// Fails with [`AdoptionError::Injected`] when the test-only fault at
/// `point` is armed for this manifest's kind (Plan 0061 D9).
#[cfg(feature = "integration-test")]
fn injected(
    point: CandidateFaultPoint,
    manifest: &HandoffManifestV1,
    what: &'static str,
) -> Result<(), AdoptionError> {
    if crate::integration_test_seams::candidate_fault(point, manifest.kind) {
        return Err(AdoptionError::Injected(what));
    }
    Ok(())
}

/// Takes the prefix only from the authenticated manifest (never the running
/// image, a memfd), re-resolves it, and re-binds the forward pair's recorded
/// sources to `<prefix>/splinterd` and `<prefix>/splinterm` as this process
/// sees them now (Plan 0061 M3.5b review). Both manifest kinds check the
/// forward pair: the package upgrade installed it at the prefix, and a
/// rollback restores the old process, not the old package.
///
/// A forward adoption refuses a mismatch. A rollback adoption only reports
/// it (the returned flag) and warns: the package may have changed again
/// since preparation, and refusing would end in a failed service that
/// destroys the Splints rollback exists to save. Live continuity outranks
/// launch authority from the prefix.
fn verify_install_prefix(
    manifest: &HandoffManifestV1,
) -> Result<(InstallPrefix, bool), AdoptionError> {
    let prefix = InstallPrefix::from_directory(&manifest.install_prefix)
        .map_err(AdoptionError::InstallPrefix)?;
    let expected_pair = if manifest.kind == ManifestKind::Rollback
        && is_nix_store_bin_prefix(&manifest.install_prefix)
    {
        &manifest.executable_pairs.rollback
    } else {
        &manifest.executable_pairs.forward
    };
    if pair_installed(&prefix, expected_pair) {
        return Ok((prefix, false));
    }
    match manifest.kind {
        ManifestKind::Forward => Err(AdoptionError::InstallPrefixMismatch),
        ManifestKind::Rollback => {
            warn!(
                prefix = %prefix.directory().display(),
                "installed pair changed since handoff preparation; rollback adopts anyway"
            );
            Ok((prefix, true))
        }
    }
}

/// Whether `<prefix>/splinterd` and `<prefix>/splinterm` are exactly `pair`'s
/// recorded sources.
fn pair_installed(prefix: &InstallPrefix, pair: &ManifestExecutablePair) -> bool {
    [
        (DAEMON_EXECUTABLE, &pair.daemon),
        (CLIENT_EXECUTABLE, &pair.client),
    ]
    .into_iter()
    .all(|(name, image)| {
        fs::symlink_metadata(prefix.directory().join(name)).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata.dev() == image.source_device
                && metadata.ino() == image.source_inode
                && metadata.uid() == image.source_owner_uid
                && metadata.mode() == image.source_mode
                && metadata.len() == image.source_size
        })
    })
}

/// Registers one inherited listener with the serving runtime's I/O driver.
///
/// Registration owns what it registers and closes it on failure, so it
/// registers a close-on-exec duplicate: the inherited descriptor stays at
/// its recorded number, recoverable for rollback, until commit.
fn register_listener(
    slot: HandoffDescriptorSlot,
    inherited: &OwnedFd,
) -> Result<tokio::net::UnixListener, AdoptionError> {
    let registration = |error| AdoptionError::ListenerRegistration { slot, error };
    let duplicate = inherited.try_clone().map_err(registration)?;
    tokio::net::UnixListener::from_std(UnixListener::from(duplicate)).map_err(registration)
}

/// Requires the durable Topology at the revision the old generation persisted
/// at its fence, and each carried Splint in it at its Lair, Dojo, and
/// incarnation.
fn verify_topology(manifest: &HandoffManifestV1, topology: &Topology) -> Result<(), AdoptionError> {
    let durable = topology.revision().get();
    // The fence persists exactly one revision, which the manifest records as
    // both values; the metadata store keeps no other generation.
    if manifest.topology_revision != durable || manifest.durable_state_generation != durable {
        return Err(AdoptionError::TopologyRevision {
            manifest: manifest.topology_revision,
            durable,
        });
    }
    for splint in &manifest.splints {
        if splint.exit != ExitDisposition::Running {
            return Err(AdoptionError::NotRunning(splint.splint_id));
        }
        let record = topology
            .find_splint(splint.splint_id)
            .ok_or(AdoptionError::MissingSplint(splint.splint_id))?;
        let placed = topology
            .find_lair(splint.lair_id)
            .and_then(|lair| lair.dojos.iter().find(|dojo| dojo.id == splint.dojo_id))
            .is_some_and(|dojo| {
                dojo.root.find_splint(splint.splint_id).is_some()
                    || topology
                        .find_floating_splint(splint.splint_id)
                        .is_some_and(|(dojo_id, _)| dojo_id == dojo.id)
            });
        if !placed {
            return Err(AdoptionError::SplintPlacement(splint.splint_id));
        }
        if record.last_incarnation != Some(splint.incarnation) {
            return Err(AdoptionError::IncarnationMismatch(splint.splint_id));
        }
    }
    Ok(())
}

fn verify_listener(slot: HandoffDescriptorSlot, listener: &OwnedFd) -> Result<(), AdoptionError> {
    let stat = fstat(listener).map_err(|_| AdoptionError::InvalidListener(slot))?;
    require_unix_stream_listener(listener.as_fd(), &stat, slot)
        .map_err(|_| AdoptionError::InvalidListener(slot))
}

/// Marks every carried Splint running. Any other Splint the Topology records
/// as running or starting has no live process in this generation, so it is
/// marked exited (Plan 0061 M3.7b review). The durable projection already
/// stores every Splint as exited; this keeps the rule independent of that.
fn mark_adopted_states(topology: &mut Topology, carried: &HashSet<SplintId>) {
    for (splint_id, state) in recorded_splint_states(topology) {
        if carried.contains(&splint_id) {
            topology.set_splint_state(splint_id, SplintState::Running);
        } else if !matches!(state, SplintState::Exited(_)) {
            topology.set_splint_state(splint_id, SplintState::Exited(0));
        }
    }
}

// Both restoration and incarnation allocation must visit the same set,
// including floating panes, which live outside the tiled layout tree.
fn recorded_splint_states(topology: &Topology) -> Vec<(SplintId, SplintState)> {
    let mut recorded = Vec::new();
    for lair in topology.lairs() {
        for dojo in &lair.dojos {
            collect_splint_states(&dojo.root, &mut recorded);
            recorded.extend(
                topology
                    .floating_splints(dojo.id)
                    .iter()
                    .map(|entry| (entry.splint.id, entry.splint.state)),
            );
        }
    }
    recorded
}

fn collect_splint_states(node: &LayoutNode, states: &mut Vec<(SplintId, SplintState)>) {
    match node {
        LayoutNode::Leaf(splint) => states.push((splint.id, splint.state)),
        LayoutNode::Branch { first, second, .. } => {
            collect_splint_states(first, states);
            collect_splint_states(second, states);
        }
    }
}

/// Reserves every incarnation the Topology records, so this generation never
/// reissues one, as a fresh start does.
fn reserve_recorded_incarnations(topology: &Topology) {
    for (splint_id, _) in recorded_splint_states(topology) {
        if let Some(incarnation) = topology
            .find_splint(splint_id)
            .and_then(|splint| splint.last_incarnation)
        {
            ProcessIncarnation::reserve_after(incarnation);
        }
    }
}

/// Adopts one carried incarnation, which must happen before this
/// generation's first allocation (Plan 0061 M3.3 review).
fn adopt_carried_incarnation(value: u64) -> Option<ProcessIncarnation> {
    #[cfg(not(test))]
    {
        ProcessIncarnation::adopted(value)
    }
    // The unit-test binary allocates incarnations long before any adoption.
    #[cfg(test)]
    {
        ProcessIncarnation::carried_for_test(value)
    }
}

async fn reload_policy(
    path: Option<PathBuf>,
    topology: &Topology,
) -> Result<(PolicyStore, PolicyGeneration), AdoptionError> {
    let candidate = tokio::task::spawn_blocking(move || policy::prepare(path))
        .await
        .map_err(AdoptionError::TaskFailed)?;
    let mut store = PolicyStore::default();
    let generation = store.publish(candidate, topology);
    if let Some(diagnostic) = &generation.diagnostic {
        warn!(generation = generation.id, %diagnostic, "persistent policy rejected at handoff adoption; installed deny-all generation");
    }
    Ok((store, generation))
}

/// How one carried scope's adoption ended on the blocking pool.
enum ScopeOutcome<S: ProcessPlacement> {
    Adopted(RetainOnDrop<S>),
    /// No scope to adopt and none to stop under the child: it has exited,
    /// or, with cgroups optional, systemd has neither its scope nor its
    /// Dojo slice because the old generation ran it uncontained.
    Uncontained,
}

/// Adopts every carried scope, in manifest order, on the blocking pool:
/// [`WorkloadUnitManager::adopt_scope`] holds a lock across D-Bus calls.
///
/// A scope that fails for a child that has exited is tolerated, and that
/// Splint runs uncontained. So does a running child when cgroups are
/// optional and systemd has neither its scope nor its Dojo slice loaded: the
/// old generation ran it uncontained (its manager never connected), and no
/// slice exists that could stop under it. Any other failure for a running
/// child fails the adoption (the sibling-kill rule): with its slice loaded,
/// continuing uncounted would let that slice stop under it. Every adopted
/// scope is wrapped so that a panic, an early return, or a dropped adoption
/// future retains it rather than stopping it.
async fn adopt_scopes<A: WorkloadScopeAdopter>(
    adopter: &A,
    guard: &mut AdoptionGuard<A::Scope>,
    cgroups_required: bool,
) -> Result<(), AdoptionError> {
    let identities = guard
        .pending
        .iter()
        .map(|pending| retained_scope(&pending.evidence))
        .collect::<Vec<_>>();
    let adopter = adopter.clone();
    let (outcomes, failure) = tokio::task::spawn_blocking(move || {
        let mut outcomes = Vec::with_capacity(identities.len());
        for retained in &identities {
            match adopter.adopt_scope(retained) {
                Ok(scope) => outcomes.push(ScopeOutcome::Adopted(RetainOnDrop::new(scope))),
                // Checked after the failure: a child cannot come back, so an
                // exit seen now explains the failure.
                Err(_) if child_has_exited(retained.child_pid()) => {
                    outcomes.push(ScopeOutcome::Uncontained);
                }
                Err(_)
                    if !cgroups_required
                        && adopter
                            .retained_units_absent(retained)
                            .is_ok_and(|absent| absent) =>
                {
                    outcomes.push(ScopeOutcome::Uncontained);
                }
                Err(error) => return (outcomes, Some(error)),
            }
        }
        (outcomes, None)
    })
    .await
    .map_err(AdoptionError::TaskFailed)?;
    let failed_index = outcomes.len();
    for (pending, outcome) in guard.pending.iter_mut().zip(outcomes) {
        if let ScopeOutcome::Adopted(mut scope) = outcome
            && let Some(scope) = scope.take()
        {
            pending.placement = RetainOnDrop::new(AdoptedPlacement::Scope(scope));
        }
    }
    match failure {
        Some(error) => Err(AdoptionError::WorkloadScope {
            splint_id: guard.pending[failed_index].evidence.splint_id,
            error: Box::new(error),
        }),
        None => Ok(()),
    }
}

/// Reclaims the slice of each Dojo the handoff names (a carried Splint's,
/// or an excluded Splint's) when no adopted scope counts it, only when
/// systemd proves it empty. A Dojo whose Splints all exited before capture
/// still has its slice loaded, uncounted by this generation, so a later
/// launch there would otherwise fail with `UnitExists`. A failed request is
/// reported in the committed adoption, never as a refusal.
async fn reclaim_leftover_slices<A: WorkloadScopeAdopter>(
    adopter: &A,
    guard: &AdoptionGuard<A::Scope>,
    excluded: &[ManifestExcludedSplint],
) -> Result<(Vec<DojoId>, Vec<DojoId>), AdoptionError> {
    let carried = guard
        .pending
        .iter()
        .map(|pending| {
            pending
                .evidence
                .workload_dojo_id
                .unwrap_or(pending.evidence.dojo_id)
        })
        .chain(
            excluded
                .iter()
                .map(|splint| splint.workload_dojo_id.unwrap_or(splint.dojo_id)),
        )
        .collect::<BTreeSet<_>>();
    let counted = guard
        .pending
        .iter()
        .filter(|pending| matches!(pending.placement.get(), Some(AdoptedPlacement::Scope(_))))
        .map(|pending| {
            pending
                .evidence
                .workload_dojo_id
                .unwrap_or(pending.evidence.dojo_id)
        })
        .collect::<BTreeSet<_>>();
    let leftovers = carried.difference(&counted).copied().collect::<Vec<_>>();
    if leftovers.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let adopter = adopter.clone();
    tokio::task::spawn_blocking(move || {
        let mut reclaimed = Vec::new();
        let mut unreclaimed = Vec::new();
        for dojo_id in leftovers {
            match adopter.reclaim_empty_dojo_slice(dojo_id) {
                Ok(DojoSliceReclaim::Stopped) => reclaimed.push(dojo_id),
                Ok(DojoSliceReclaim::Absent | DojoSliceReclaim::Referenced) => {}
                Ok(DojoSliceReclaim::Occupied) => {
                    warn!(%dojo_id, "leftover Dojo slice still holds processes; launches there fail until it empties");
                    unreclaimed.push(dojo_id);
                }
                Err(error) => {
                    warn!(%dojo_id, %error, "cannot reclaim leftover Dojo slice");
                    unreclaimed.push(dojo_id);
                }
            }
        }
        (reclaimed, unreclaimed)
    })
    .await
    .map_err(AdoptionError::TaskFailed)
}

/// Stages each actor with its read gate closed, in manifest order. A failed
/// stage puts that Splint's untouched inputs back, and the caller unwinds
/// every staged one.
fn stage_actors<S: ProcessPlacement>(
    guard: &mut AdoptionGuard<S>,
    base: &LiveSplintConfig,
) -> Result<(), AdoptionError> {
    let mut pending = std::mem::take(&mut guard.pending).into_iter();
    while let Some(splint) = pending.next() {
        let PendingSplint {
            evidence,
            checkpoint_descriptor,
            terminal,
            pty,
            incarnation,
            scrollback_lines,
            placement,
        } = splint;
        let Some(incarnation) = incarnation else {
            guard.pending.push(PendingSplint {
                evidence,
                checkpoint_descriptor,
                terminal,
                pty,
                incarnation,
                scrollback_lines,
                placement,
            });
            guard.pending.extend(pending);
            return Err(AdoptionError::UnexpectedPhase);
        };
        let mut config = base.clone();
        config.columns = evidence.size.columns;
        config.rows = evidence.size.rows;
        config.pixel_width = evidence.size.pixel_width;
        config.pixel_height = evidence.size.pixel_height;
        if let Some(lines) = scrollback_lines {
            config.terminal.scrollback_lines = lines;
        }
        match LiveSplintRuntime::adopt_staged(
            evidence.splint_id,
            incarnation,
            pty,
            terminal,
            config,
            placement.into_inner(),
        ) {
            Ok(staged) => guard.staged.push(StagedSplint(Some(StagedParts {
                evidence,
                checkpoint_descriptor,
                incarnation,
                staged,
            }))),
            Err(failure) => {
                let splint_id = evidence.splint_id;
                let inputs = failure.inputs;
                guard.pending.push(PendingSplint {
                    evidence,
                    checkpoint_descriptor,
                    terminal: inputs.terminal,
                    pty: inputs.session,
                    incarnation: Some(incarnation),
                    scrollback_lines,
                    placement: RetainOnDrop::new(inputs.placement),
                });
                guard.pending.extend(pending);
                return Err(AdoptionError::LiveRuntime {
                    splint_id,
                    error: Box::new(failure.error),
                });
            }
        }
    }
    Ok(())
}

impl<S: ProcessPlacement> StagedAdoption<S> {
    /// The generation this daemon will serve, from the authenticated manifest.
    #[must_use]
    pub const fn daemon_generation(&self) -> u64 {
        self.shell.manifest.target_daemon_generation
    }

    /// Abandons the staged adoption before commit, for a cooperative
    /// rollback, and returns every owned part as a refused adoption does.
    #[must_use]
    pub fn abort(self) -> AdoptionRecovery {
        let guard = AdoptionGuard {
            staged: self.splints,
            pending: Vec::new(),
        };
        self.shell
            .fail(AdoptionError::Aborted, guard)
            .into_recovery()
    }

    /// Commits the adoption: starts every staged actor, which opens its read
    /// gate, and releases the rollback-only descriptors. Then, and only then,
    /// each carried Window staging found live is sent one outcome on its
    /// continuation channel (`Adopted` from a forward daemon, `RolledBack`
    /// from the rollback daemon, with the generation this daemon serves) and
    /// held for its resume claim; an exited one, kept only so a rollback
    /// would find every recorded owner, is closed
    /// ([`crate::handoff_window_carry`]).
    ///
    /// Nothing here can fail or panic: each actor starts on the runtime that
    /// staged it, entered explicitly, the lifecycle edge from the staged
    /// phase to committed is always valid, and a Window that cannot be
    /// announced is dropped rather than failing the commit. This is the last step before the
    /// first post-checkpoint PTY read; after it, no cooperative rollback is
    /// permitted.
    #[allow(
        clippy::too_many_lines,
        reason = "the single commit transition retains rollback executables, releases rollback descriptors, and announces carried Windows atomically"
    )]
    #[must_use]
    pub fn commit(self) -> CommittedAdoption {
        let Self {
            runtime,
            shell,
            splints,
            prepared,
            exited_before_adoption,
        } = self;
        let AdoptionShell {
            mut lifecycle,
            manifest,
            counterpart_manifest,
            windows,
            listener,
            image_listener,
            current_manifest_descriptor,
            counterpart_manifest_descriptor,
            running_daemon,
            forward_client,
            rollback_daemon,
            rollback_client,
            closed_unexpected,
        } = shell;
        // Valid by construction: only an adoption staged from
        // `AdoptionStaged` reaches here.
        let _ = lifecycle.transition(HandoffPhase::Committed);
        let _entered = runtime.enter();
        let splints = splints
            .into_iter()
            .filter_map(|mut staged| staged.0.take())
            .map(|parts| AdoptedSplint {
                lair_id: parts.evidence.lair_id,
                dojo_id: parts.evidence.dojo_id,
                splint_id: parts.evidence.splint_id,
                incarnation: parts.incarnation,
                runtime: parts.staged.commit(),
            })
            .collect();
        // Retain the adopted generation's sealed daemon/client memfd pair so
        // chained live upgrades work without a restart. For a forward adoption,
        // `forward_client` is duplicated close-on-exec so both the pinned
        // trusted client snapshot and the retained rollback authority keep
        // their own owners on the exact same sealed memfd.
        let retained_rollback = match manifest.kind {
            ManifestKind::Forward => retain_adopted_rollback_pair(
                prepared.install_prefix.directory(),
                running_daemon,
                fcntl_dupfd_cloexec(&forward_client, 0).ok(),
                &manifest.executable_pairs.forward,
            ),
            ManifestKind::Rollback => retain_adopted_rollback_pair(
                prepared.install_prefix.directory(),
                Some(rollback_daemon),
                Some(rollback_client),
                &manifest.executable_pairs.rollback,
            ),
        };
        drop((
            counterpart_manifest,
            current_manifest_descriptor,
            counterpart_manifest_descriptor,
            listener,
            image_listener,
        ));
        let handoff_listeners = ListenerDescriptors {
            listener: prepared.listener.as_raw_fd(),
            image_listener: prepared.image_listener.as_raw_fd(),
        };
        let image = match manifest.kind {
            ManifestKind::Forward => &manifest.executable_pairs.forward.daemon,
            ManifestKind::Rollback => &manifest.executable_pairs.rollback.daemon,
        };
        let daemon_image = AdoptedDaemonImage {
            device: image.source_device,
            inode: image.source_inode,
            sha256: image.source_sha256,
        };
        // After commit only: every live carried Window learns the outcome,
        // and staging's exited ones close now that no rollback can need
        // their owners.
        let outcome = HandoffOutcome {
            kind: match manifest.kind {
                ManifestKind::Forward => HandoffOutcomeKind::Adopted,
                ManifestKind::Rollback => HandoffOutcomeKind::RolledBack,
            },
            daemon_generation: manifest.target_daemon_generation,
        };
        let (windows, window_announcement) = announce_and_hold(
            windows,
            &manifest.splints,
            outcome,
            HANDOFF_WINDOW_RESUME_HOLD,
        );
        CommittedAdoption {
            handoff_id: manifest.handoff_id.bytes(),
            rollback: manifest.kind == ManifestKind::Rollback,
            source_daemon_generation: manifest.source_daemon_generation,
            daemon_generation: manifest.target_daemon_generation,
            daemon_image,
            install_prefix: prepared.install_prefix,
            install_pair_mismatch: prepared.install_pair_mismatch,
            topology: prepared.topology,
            policy: prepared.policy,
            policy_generation: prepared.policy_generation,
            splints,
            listener: prepared.listener,
            image_listener: prepared.image_listener,
            handoff_listeners,
            forward_client,
            retained_rollback,
            exited_before_adoption,
            reclaimed_slices: prepared.reclaimed_slices,
            unreclaimed_slices: prepared.unreclaimed_slices,
            closed_unexpected,
            windows,
            window_announcement,
            excluded_splints: manifest.excluded_splints,
            lifecycle,
        }
    }
}

fn retain_adopted_rollback_pair(
    install_prefix: &Path,
    daemon: Option<OwnedFd>,
    client: Option<OwnedFd>,
    pair: &ManifestExecutablePair,
) -> Option<RetainedRollbackExecutables> {
    let (Some(daemon_fd), Some(client_fd)) = (daemon, client) else {
        return None;
    };
    let (daemon_source, daemon_snapshot) =
        manifest_image_identities(install_prefix.join(DAEMON_EXECUTABLE), &pair.daemon);
    let (client_source, client_snapshot) =
        manifest_image_identities(install_prefix.join(CLIENT_EXECUTABLE), &pair.client);
    match RetainedRollbackExecutables::from_adopted_pair(
        install_prefix,
        daemon_fd,
        daemon_source,
        daemon_snapshot,
        client_fd,
        client_source,
        client_snapshot,
    ) {
        Ok(retained) => Some(retained),
        Err(error) => {
            warn!(
                %error,
                "daemon handoff: could not retain adopted executable pair for chained upgrades"
            );
            None
        }
    }
}

fn manifest_image_identities(
    path: PathBuf,
    image: &ManifestExecutableImage,
) -> (ExecutableSourceIdentity, ExecutableSnapshotIdentity) {
    (
        ExecutableSourceIdentity {
            path,
            device: image.source_device,
            inode: image.source_inode,
            owner_uid: image.source_owner_uid,
            mode: image.source_mode,
            size: image.source_size,
            sha256: image.source_sha256,
        },
        ExecutableSnapshotIdentity {
            device: image.snapshot_device,
            inode: image.snapshot_inode,
            size: image.snapshot_size,
            sha256: image.snapshot_sha256,
            seals: SealFlags::from_bits_retain(image.snapshot_seals),
        },
    )
}

fn retained_scope(evidence: &ManifestSplint) -> RetainedWorkloadScope {
    RetainedWorkloadScope::new(
        evidence.workload_dojo_id.unwrap_or(evidence.dojo_id),
        evidence.splint_id,
        evidence.incarnation,
        evidence.pty.child_pid,
    )
}

/// Whether `pid` is this process's child and has exited, without consuming
/// its status. Anything else, including a query failure, reads as running,
/// so a doubtful scope failure fails closed.
pub(crate) fn child_has_exited(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    matches!(
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ),
        Ok(Some(_))
    )
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::net::UnixStream,
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    use splinterm_core::TopologyDocument;
    use splinterm_terminal::{SharedImageBudget, SharedKittyUploadBudget};
    use tokio::time;

    use super::*;
    use crate::handoff_manifest::ControllerDisposition;
    use crate::handoff_window_carry::assert_end_of_file;
    use crate::{
        HandedOffSplint, LiveSplintHandle,
        candidate_bootstrap::{CandidateBootstrapError, RuntimeStageForTest},
        handoff_prepare::tests::{
            ADOPTION_BUDGET_BYTES, CAT, OldSideHandoff, TestFleet, config, hand_off_fleet,
            snapshot_text,
        },
    };

    #[test]
    fn uncontained_with_launch_dojo_preserves_slice_without_verifying_workload_scope() {
        let dojo_id = DojoId::new();
        let placement: AdoptedPlacement<FakeScope> =
            AdoptedPlacement::UncontainedWithLaunchDojo(dojo_id);
        assert_eq!(placement.workload_dojo_id(), Some(dojo_id));
        assert!(!placement.has_verified_workload_scope());
        placement.release();

        let uncontained: AdoptedPlacement<FakeScope> = AdoptedPlacement::Uncontained;
        assert_eq!(uncontained.workload_dojo_id(), None);
        assert!(!uncontained.has_verified_workload_scope());
        uncontained.release();
    }

    /// Records what adoption did with each scope. A scope dropped without a
    /// release or retain would have stopped its systemd unit.
    #[derive(Clone, Default)]
    struct FakeAdopter(Arc<FakeState>);

    #[derive(Default)]
    struct FakeState {
        events: Mutex<Vec<&'static str>>,
        refused: Mutex<HashSet<SplintId>>,
        /// Splints whose scope and Dojo slice systemd does not have.
        unplaced: Mutex<HashSet<SplintId>>,
        reclaims: Mutex<Vec<DojoId>>,
    }

    impl FakeAdopter {
        fn record(&self, event: &'static str) {
            self.0.events.lock().unwrap().push(event);
        }

        fn count(&self, event: &str) -> usize {
            let events = self.0.events.lock().unwrap();
            events.iter().filter(|name| **name == event).count()
        }

        fn refuse(&self, splint_id: SplintId) {
            self.0.refused.lock().unwrap().insert(splint_id);
        }
    }

    struct FakeScope {
        slice: DojoId,
        adopter: FakeAdopter,
        settled: bool,
    }

    impl ProcessPlacement for FakeScope {
        fn workload_dojo_id(&self) -> Option<DojoId> {
            Some(self.slice)
        }

        fn release(mut self) {
            self.settled = true;
            self.adopter.record("release");
        }

        fn retain_for_handoff(mut self) {
            self.settled = true;
            self.adopter.record("retain");
        }
    }

    impl Drop for FakeScope {
        fn drop(&mut self) {
            if !self.settled {
                self.adopter.record("stop");
            }
        }
    }

    impl WorkloadScopeAdopter for FakeAdopter {
        type Scope = FakeScope;

        fn adopt_scope(
            &self,
            retained: &RetainedWorkloadScope,
        ) -> Result<FakeScope, WorkloadUnitError> {
            if self
                .0
                .refused
                .lock()
                .unwrap()
                .contains(&retained.splint_id())
            {
                return Err(WorkloadUnitError::RetainedScopeMismatch);
            }
            self.record("adopt");
            Ok(FakeScope {
                slice: retained.dojo_id(),
                adopter: self.clone(),
                settled: false,
            })
        }

        fn reclaim_empty_dojo_slice(
            &self,
            dojo_id: DojoId,
        ) -> Result<DojoSliceReclaim, WorkloadUnitError> {
            self.0.reclaims.lock().unwrap().push(dojo_id);
            Ok(DojoSliceReclaim::Stopped)
        }

        fn retained_units_absent(
            &self,
            retained: &RetainedWorkloadScope,
        ) -> Result<bool, WorkloadUnitError> {
            Ok(self
                .0
                .unplaced
                .lock()
                .unwrap()
                .contains(&retained.splint_id()))
        }
    }

    /// One old generation handed off in process, and the candidate stage an
    /// exec would have produced from the same descriptors.
    struct Harness {
        stage: Option<CandidateRuntimeStage>,
        topology: Topology,
        manifest: HandoffManifestV1,
        directory: PathBuf,
        _old: OldSideHandoff,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn listener(path: &Path) -> OwnedFd {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener.into()
    }

    /// Records each Window in `manifest` with its two slots at its owners'
    /// numbers, and returns the owners in manifest order.
    fn add_windows(
        manifest: &mut HandoffManifestV1,
        windows: Vec<WindowFixture>,
    ) -> Vec<(OwnedFd, OwnedFd)> {
        let mut owners = Vec::with_capacity(windows.len());
        for window in windows {
            for (slot, owner) in [
                (
                    HandoffDescriptorSlot::ClientProcess(window.record.index),
                    &window.process,
                ),
                (
                    HandoffDescriptorSlot::Continuation(window.record.index),
                    &window.continuation,
                ),
            ] {
                manifest
                    .descriptors
                    .push(crate::handoff_manifest::ManifestDescriptor {
                        slot,
                        inherited_fd: u32::try_from(owner.as_raw_fd()).unwrap(),
                    });
            }
            manifest.windows.push(window.record);
            owners.push((window.process, window.continuation));
        }
        manifest.descriptors.sort_by_key(|entry| entry.slot);
        owners
    }

    /// Removes and returns the entry for `slot`.
    fn take_slot<T>(entries: &mut Vec<(u16, T)>, slot: u16) -> T {
        let index = entries.iter().position(|(s, _)| *s == slot).unwrap();
        entries.remove(index).1
    }

    impl Harness {
        /// Hands off one Splint per script. `before_staging` sees each
        /// handed-off Splint and may edit the manifest before staging.
        async fn new(
            scripts: &[&str],
            before_staging: impl FnOnce(&[(u16, HandedOffSplint)], &mut HandoffManifestV1),
        ) -> Self {
            match Self::try_new(scripts, Vec::new(), before_staging).await {
                Ok(harness) => harness,
                Err((error, _)) => panic!("staging refused the harness candidate: {error}"),
            }
        }

        /// [`Self::new`], returning a staging refusal with the manifest
        /// (whose children the refusal hung up) instead of panicking.
        async fn try_new(
            scripts: &[&str],
            windows: Vec<WindowFixture>,
            before_staging: impl FnOnce(&[(u16, HandedOffSplint)], &mut HandoffManifestV1),
        ) -> Result<Self, (CandidateBootstrapError, HandoffManifestV1)> {
            Self::stage_fleet(
                TestFleet::Scripts(scripts),
                ManifestKind::Forward,
                windows,
                before_staging,
            )
            .await
        }

        async fn stage_fleet(
            source: TestFleet<'_>,
            kind: ManifestKind,
            windows: Vec<WindowFixture>,
            before_staging: impl FnOnce(&[(u16, HandedOffSplint)], &mut HandoffManifestV1),
        ) -> Result<Self, (CandidateBootstrapError, HandoffManifestV1)> {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let directory = std::env::temp_dir().join(format!(
                "sd-adopt-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            let listener_fd = listener(&directory.join("daemon.sock"));
            let image_listener_fd = listener(&directory.join("image.sock"));
            let mut old = hand_off_fleet(
                source,
                ListenerDescriptors {
                    listener: listener_fd.as_raw_fd(),
                    image_listener: image_listener_fd.as_raw_fd(),
                },
            )
            .await;
            let (mut manifest, counterpart, current_fd, other_fd) = match kind {
                ManifestKind::Forward => (
                    old.forward.clone(),
                    &old.rollback,
                    &old.forward_storage,
                    &old.rollback_storage,
                ),
                ManifestKind::Rollback => (
                    old.rollback.clone(),
                    &old.forward,
                    &old.rollback_storage,
                    &old.forward_storage,
                ),
            };
            let window_owners = add_windows(&mut manifest, windows);
            let mut handed_off = Vec::new();
            let mut checkpoints = Vec::new();
            for (slot, splint, checkpoint) in std::mem::take(&mut old.handed_off) {
                // The candidate inherits the checkpoint memfd itself.
                let body = checkpoint.body().descriptor().try_clone_to_owned().unwrap();
                checkpoints.push((slot, body));
                handed_off.push((slot, splint));
            }
            before_staging(&handed_off, &mut manifest);
            let mut masters = handed_off
                .into_iter()
                .map(|(slot, splint)| (slot, splint.session.into_parts().1))
                .collect::<Vec<_>>();
            let splints = manifest
                .splints
                .iter()
                .map(|record| {
                    let slot = record.pty.master_slot;
                    (
                        take_slot(&mut masters, slot),
                        take_slot(&mut checkpoints, slot),
                    )
                })
                .collect();
            let duplicate = |descriptor: &OwnedFd| descriptor.try_clone().unwrap();
            let stage = CandidateRuntimeStage::stage_for_test(
                RuntimeStageForTest {
                    manifest: manifest.clone(),
                    counterpart_manifest: counterpart.clone(),
                    splints,
                    windows: window_owners,
                    listener: listener_fd,
                    image_listener: image_listener_fd,
                    current_manifest_descriptor: duplicate(current_fd),
                    counterpart_manifest_descriptor: duplicate(other_fd),
                    running_daemon: Some(duplicate(match manifest.kind {
                        ManifestKind::Forward => &old.forward_daemon,
                        ManifestKind::Rollback => &old.rollback_daemon,
                    })),
                    forward_client: duplicate(&old.forward_client),
                    rollback_daemon: duplicate(&old.rollback_daemon),
                    rollback_client: duplicate(&old.rollback_client),
                },
                &SharedImageBudget::new(ADOPTION_BUDGET_BYTES),
                &SharedKittyUploadBudget::new(ADOPTION_BUDGET_BYTES),
            );
            let stage = match stage {
                Ok(stage) => stage,
                Err(error) => {
                    let _ = fs::remove_dir_all(&directory);
                    return Err((error, manifest));
                }
            };
            // The candidate loads the fenced Topology's durable form.
            let topology = TopologyDocument::from_topology(&old.topology)
                .unwrap()
                .into_topology()
                .unwrap();
            Ok(Self {
                stage: Some(stage),
                topology,
                manifest,
                directory,
                _old: old,
            })
        }

        fn inputs(&self, adopter: Option<FakeAdopter>) -> AdoptionInputs<FakeAdopter> {
            AdoptionInputs {
                topology: self.topology.clone(),
                workload_units: adopter,
                workload_cgroups_required: true,
                policy_path: None,
                live_config: config(),
            }
        }

        async fn adopt(
            &mut self,
            inputs: AdoptionInputs<FakeAdopter>,
        ) -> Result<StagedAdoption<FakeScope>, AdoptionFailure> {
            Box::pin(self.stage.take().unwrap().adopt(inputs)).await
        }

        fn splint_id(&self, index: usize) -> SplintId {
            self.manifest.splints[index].splint_id
        }

        /// Checks a refused adoption kept every part at its recorded
        /// number and killed nothing, then ends the carried children.
        fn assert_recovered(&self, recovery: AdoptionRecovery) -> Vec<RetainedWorkloadScope> {
            assert_eq!(recovery.lifecycle.phase(), HandoffPhase::RollingBack);
            assert_eq!(recovery.splint_count(), self.manifest.splints.len());
            let retained = recovery.retained_scopes().to_vec();
            for (stage, record) in recovery
                .authorities
                .splints
                .into_iter()
                .zip(&self.manifest.splints)
            {
                assert_eq!(stage.evidence, *record);
                let recorded = self
                    .manifest
                    .descriptors
                    .iter()
                    .find(|entry| {
                        entry.slot == HandoffDescriptorSlot::PtyMaster(record.pty.master_slot)
                    })
                    .unwrap();
                assert_eq!(
                    u32::try_from(stage.pty.master_raw_fd()).unwrap(),
                    recorded.inherited_fd
                );
                assert!(child_is_running(record.pty.child_pid), "nothing is killed");
                stage.pty.kill_child_and_wait().unwrap();
            }
            retained
        }
    }

    fn no_change(_: &[(u16, HandedOffSplint)], _: &mut HandoffManifestV1) {}

    /// One carried Window as the harness candidate inherits it: its manifest
    /// record, its pidfd, and the daemon end of its continuation channel.
    struct WindowFixture {
        record: crate::handoff_manifest::ManifestWindow,
        process: OwnedFd,
        continuation: OwnedFd,
    }

    /// A stand-in Window process and the client end of its continuation
    /// channel. Dropping it kills and reaps the process.
    struct TestWindow {
        child: std::process::Child,
        client: OwnedFd,
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl TestWindow {
        /// What the client end reads now: `Some(packet)`, an empty packet
        /// for end of file, or `None` while the channel is open and empty.
        fn read(&self) -> Option<Vec<u8>> {
            read_continuation(&self.client)
        }
    }

    fn read_continuation(client: &OwnedFd) -> Option<Vec<u8>> {
        let mut buffer = [0_u8; 64];
        match rustix::net::recv(client, &mut buffer, rustix::net::RecvFlags::DONTWAIT) {
            Ok((read, _)) => Some(buffer[..read].to_vec()),
            Err(rustix::io::Errno::AGAIN) => None,
            Err(error) => panic!("continuation read failed: {error}"),
        }
    }

    /// A live stand-in Window `index` with `connections`, as the old
    /// generation would carry it.
    fn test_window(index: u8, connections: &[u64]) -> (TestWindow, WindowFixture) {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let process = rustix::process::pidfd_open(
            Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
            rustix::process::PidfdFlags::empty(),
        )
        .unwrap();
        let (continuation, client) = rustix::net::socketpair(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::SEQPACKET,
            rustix::net::SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::sockopt::set_socket_passcred(&continuation, true).unwrap();
        let record = crate::handoff_manifest::ManifestWindow {
            index,
            pid,
            start_time: crate::handoff_window_carry::process_start_time(pid).unwrap(),
            client_device: 1,
            client_inode: 2,
            old_connections: connections.to_vec(),
        };
        (
            TestWindow { child, client },
            WindowFixture {
                record,
                process,
                continuation,
            },
        )
    }

    /// A stand-in Window whose process exited, and was reaped, after the old
    /// generation recorded it.
    fn exited_window(index: u8, connections: &[u64]) -> (TestWindow, WindowFixture) {
        let (mut window, fixture) = test_window(index, connections);
        window.child.kill().unwrap();
        window.child.wait().unwrap();
        (window, fixture)
    }

    /// After commit, every live carried Window reads exactly one `Adopted`
    /// outcome naming the new generation and is held with the controller
    /// its connection held; a Window whose process exited before staging
    /// is dropped without rollback, its owners kept until commit and closed
    /// by it, and sent nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_announces_adopted_to_live_windows_and_closes_exited_ones() {
        let (live, live_fixture) = test_window(0, &[7, 8]);
        let (exited, exited_fixture) = exited_window(1, &[9]);
        let mut harness = Harness::try_new(
            &[CAT, CAT],
            vec![live_fixture, exited_fixture],
            |_, manifest| {
                manifest.splints[0].controller = ControllerDisposition::HeldBy {
                    window: 0,
                    connection: 8,
                };
                // A dropped Window's controller is never restored.
                manifest.splints[1].controller = ControllerDisposition::HeldBy {
                    window: 1,
                    connection: 9,
                };
            },
        )
        .await
        .map_err(|(error, _)| error)
        .unwrap();
        let staged = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap();
        // Nothing is sent before commit, and the exited Window's owners are
        // still held for a rollback.
        assert_eq!(live.read(), None);
        assert_eq!(exited.read(), None);
        let committed = staged.commit();
        assert_eq!(
            committed.window_announcement,
            WindowAnnouncement {
                announced: 1,
                exited: 1,
                unsent: 0,
                placeholders: 1,
            }
        );
        let packet = live.read().unwrap();
        assert_eq!(
            HandoffOutcome::decode(&packet),
            Ok(HandoffOutcome {
                kind: HandoffOutcomeKind::Adopted,
                daemon_generation: 2,
            })
        );
        assert_eq!(live.read(), None, "exactly one outcome");
        // Closed at commit, unannounced.
        assert_end_of_file(&exited.client);
        assert!(committed.windows.is_held());
        assert_eq!(committed.windows.window_count(), 1);
        assert_eq!(
            committed.windows.placeholders(),
            [crate::handoff_window_carry::ControllerPlaceholder {
                splint_id: harness.manifest.splints[0].splint_id,
                incarnation: harness.manifest.splints[0].incarnation,
                window: 0,
                connection: 8,
            }]
        );
        committed.windows.release();
        assert_end_of_file(&live.client);
        shut_down(committed).await;
    }

    /// The rollback generation sends `RolledBack` instead, after its own
    /// commit, with the generation it serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rollback_commit_announces_rolled_back() {
        let (window, fixture) = test_window(0, &[3]);
        let mut harness = Harness::try_new(&[CAT], vec![fixture], |_, manifest| {
            manifest.kind = ManifestKind::Rollback;
        })
        .await
        .map_err(|(error, _)| error)
        .unwrap();
        let committed = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap()
            .commit();
        assert!(committed.rollback);
        assert_eq!(
            HandoffOutcome::decode(&window.read().unwrap()),
            Ok(HandoffOutcome {
                kind: HandoffOutcomeKind::RolledBack,
                daemon_generation: harness.manifest.target_daemon_generation,
            })
        );
        assert_eq!(committed.window_announcement.announced, 1);
        assert!(committed.windows.placeholders().is_empty());
        committed.windows.release();
        shut_down(committed).await;
    }

    /// A Window a forward candidate refuses (here a live process that is
    /// not the recorded one) fails its staging, so it rolls back. The
    /// rollback generation refuses the same Window the same way, but drops
    /// it instead: it adopts every Splint, and the Window gets no outcome
    /// and its channel closes at commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rollback_generation_drops_a_window_it_refuses_and_carries_every_splint() {
        let mismatched = |index| {
            let (window, mut fixture) = test_window(index, &[6]);
            fixture.record.start_time += 1;
            (window, fixture)
        };
        let (_forward_window, fixture) = mismatched(0);
        let refused = Harness::try_new(&[CAT], vec![fixture], no_change).await;
        let Err((error, manifest)) = refused else {
            panic!("a forward candidate must refuse a mismatched Window");
        };
        assert!(
            matches!(
                error,
                CandidateBootstrapError::WindowIdentity(HandoffDescriptorSlot::ClientProcess(0))
            ),
            "{error}"
        );
        // The refusal dropped the staged PTYs; reap the hung-up children.
        reap_hung_up(&manifest);

        let (window, fixture) = mismatched(0);
        let mut harness = Harness::try_new(&[CAT, CAT], vec![fixture], |_, manifest| {
            manifest.kind = ManifestKind::Rollback;
            manifest.splints[0].controller = ControllerDisposition::HeldBy {
                window: 0,
                connection: 6,
            };
        })
        .await
        .map_err(|(error, _)| error)
        .unwrap();
        let staged = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap();
        assert_eq!(window.read(), None, "owners are held until commit");
        let committed = staged.commit();
        assert!(committed.rollback);
        assert_eq!(committed.splints.len(), 2);
        assert_eq!(
            committed.window_announcement,
            WindowAnnouncement {
                exited: 1,
                ..WindowAnnouncement::default()
            }
        );
        assert!(!committed.windows.is_held());
        assert_end_of_file(&window.client);
        for adopted in &committed.splints {
            assert_echoes(&adopted.runtime.handle(), "after-dropped-window").await;
        }
        shut_down(committed).await;
    }

    /// A pre-commit failure returns every Window's owners, an exited one's
    /// included, and the rollback enumeration binds each at its recorded
    /// slot and number; no Window was sent anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_adoption_keeps_every_window_owner_for_rollback() {
        let (exited, exited_fixture) = exited_window(0, &[4]);
        let (live, live_fixture) = test_window(1, &[5]);
        let mut harness = Harness::try_new(&[CAT], vec![exited_fixture, live_fixture], no_change)
            .await
            .map_err(|(error, _)| error)
            .unwrap();
        let staged = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap();
        let recovery = staged.abort();
        assert_eq!(recovery.lifecycle.phase(), HandoffPhase::RollingBack);
        assert_eq!(recovery.authorities.windows.len(), 2);
        let owners = crate::handoff_rollback::staged_owners(&recovery.authorities).unwrap();
        for index in [0, 1] {
            for slot in [
                HandoffDescriptorSlot::ClientProcess(index),
                HandoffDescriptorSlot::Continuation(index),
            ] {
                let recorded = harness
                    .manifest
                    .descriptors
                    .iter()
                    .find(|entry| entry.slot == slot)
                    .unwrap()
                    .inherited_fd;
                let owner = owners.iter().find(|owner| owner.slot() == slot).unwrap();
                assert_eq!(u32::try_from(owner.raw_fd()).unwrap(), recorded, "{slot:?}");
            }
        }
        assert_eq!(exited.read(), None);
        assert_eq!(live.read(), None);
        harness.assert_recovered(recovery);
    }

    fn child_is_running(pid: u32) -> bool {
        let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        matches!(
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ),
            Ok(None)
        )
    }

    async fn assert_echoes(handle: &LiveSplintHandle, token: &str) {
        time::timeout(Duration::from_secs(5), async {
            handle
                .input(format!("{token}\n").into_bytes())
                .await
                .unwrap();
            while !snapshot_text(&handle.snapshot().await.unwrap()).contains(token) {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("an adopted Splint reads its PTY and takes input");
    }

    async fn accept_one(listener: &tokio::net::UnixListener) {
        time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the registered listener accepts")
            .unwrap();
    }

    /// Replaces `<prefix>/splinterd` with a new inode, as a later package
    /// upgrade would between preparation and adoption.
    fn reinstall_daemon(prefix: &Path) {
        let staged = prefix.join(".splinterd.reinstalled");
        fs::write(&staged, "reinstalled-daemon").unwrap();
        fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        fs::rename(&staged, prefix.join(DAEMON_EXECUTABLE)).unwrap();
    }

    async fn shut_down(committed: CommittedAdoption) {
        for adopted in committed.splints {
            adopted.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a systemd user manager and creates disposable PTY scopes"]
    async fn systemd_moved_splint_and_witness_survive_forward_and_rollback_adoption() {
        use crate::cgroup::WorkloadMemoryPolicy;

        let manager =
            || WorkloadUnitManager::connect(WorkloadMemoryPolicy::default(), None).unwrap();
        for kind in [ManifestKind::Forward, ManifestKind::Rollback] {
            let old = manager();
            let mut harness =
                Harness::stage_fleet(TestFleet::MovedInSystemd(&old), kind, Vec::new(), no_change)
                    .await
                    .unwrap();
            old.shutdown().unwrap();
            let records = &harness.manifest.splints;
            assert_eq!(records.len(), 2);
            let scopes: Vec<_> = records.iter().map(retained_scope).collect();
            assert_ne!(records[0].dojo_id, records[1].dojo_id);
            assert_eq!(scopes[0].dojo_slice(), scopes[1].dojo_slice());
            let fresh = manager();
            let inputs = AdoptionInputs {
                topology: harness.topology.clone(),
                workload_units: Some(fresh.clone()),
                workload_cgroups_required: true,
                policy_path: None,
                live_config: config(),
            };
            let stage = harness.stage.take().unwrap();
            let committed = Box::pin(stage.adopt(inputs)).await.unwrap().commit();
            assert_eq!(committed.rollback, kind == ManifestKind::Rollback);
            assert_eq!(committed.splints.len(), 2);
            for pane in &committed.splints {
                assert_echoes(&pane.runtime.handle(), "both-survived").await;
            }
            shut_down(committed).await;
            for scope in &scopes {
                assert!(fresh.retained_units_absent(scope).unwrap());
            }
            fresh.shutdown().unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn moved_shell_keeps_its_launch_slice_across_adoption_and_rollback() {
        for kind in [ManifestKind::Forward, ManifestKind::Rollback] {
            let launch = DojoId::new();
            let mut harness = Harness::new(&[CAT, CAT], |_, manifest| {
                manifest.kind = kind;
                manifest.splints[0].workload_dojo_id = Some(launch);
            })
            .await;
            let adopter = FakeAdopter::default();
            let committed = harness
                .adopt(harness.inputs(Some(adopter.clone())))
                .await
                .unwrap()
                .commit();
            assert!(adopter.0.reclaims.lock().unwrap().is_empty());
            let moved = &committed.splints[0];
            assert_eq!(moved.dojo_id, harness.manifest.splints[0].dojo_id);
            assert_ne!(moved.dojo_id, launch);
            let lease = moved.runtime.handle().prepare_pty_handoff().await.unwrap();
            assert_eq!(lease.evidence().workload_dojo_id, Some(launch));
            lease.resume().await.unwrap();
            for pane in &committed.splints {
                assert_echoes(&pane.runtime.handle(), "still-running").await;
            }
            shut_down(committed).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_in_process_round_trip_adopts_live_splints_and_commits() {
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let adopter = FakeAdopter::default();
        let carried_max = harness
            .manifest
            .splints
            .iter()
            .map(|splint| splint.incarnation)
            .max()
            .unwrap();
        let staged = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap();
        assert_eq!(staged.daemon_generation(), 2);
        assert_eq!(adopter.count("adopt"), 2);
        let committed = staged.commit();

        assert!(committed.committed());
        assert!(!committed.rollback);
        assert_eq!(committed.source_daemon_generation, 1);
        assert_eq!(committed.daemon_generation, 2);
        assert_eq!(
            committed.install_prefix.directory(),
            harness.manifest.install_prefix
        );
        assert!(committed.exited_before_adoption.is_empty());
        assert!(committed.reclaimed_slices.is_empty());
        assert!(committed.unreclaimed_slices.is_empty());
        assert!(committed.policy_generation.diagnostic.is_none());
        // Every carried incarnation is reserved before this generation's
        // first allocation.
        assert!(ProcessIncarnation::allocate().value() > carried_max);
        assert_eq!(committed.splints.len(), 2);
        for (adopted, record) in committed.splints.iter().zip(&harness.manifest.splints) {
            assert_eq!(adopted.splint_id, record.splint_id);
            assert_eq!(
                (adopted.lair_id, adopted.dojo_id),
                (record.lair_id, record.dojo_id)
            );
            assert_eq!(adopted.incarnation.value(), record.incarnation);
            assert_eq!(adopted.runtime.handle().child_pid(), record.pty.child_pid);
            assert_eq!(
                committed
                    .topology
                    .find_splint(record.splint_id)
                    .unwrap()
                    .state,
                SplintState::Running
            );
            assert_echoes(&adopted.runtime.handle(), "after-adoption").await;
        }
        // Both listeners were registered before commit and accept at their
        // bound paths; the record names the registered descriptors.
        assert!(!committed.install_pair_mismatch);
        assert_eq!(
            committed.handoff_listeners,
            ListenerDescriptors {
                listener: committed.listener.as_raw_fd(),
                image_listener: committed.image_listener.as_raw_fd(),
            }
        );
        for (name, listener) in [
            ("daemon.sock", &committed.listener),
            ("image.sock", &committed.image_listener),
        ] {
            let _client = UnixStream::connect(harness.directory.join(name)).unwrap();
            accept_one(listener).await;
        }
        assert_eq!(adopter.count("stop"), 0);
        for adopted in committed.splints {
            adopted.runtime.shutdown().await.unwrap();
        }
        // Each exit releases its adopted scope through the normal path.
        assert_eq!(adopter.count("release"), 2);
        assert_eq!(adopter.count("stop"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_splint_whose_scope_fails_rolls_back_the_whole_adoption() {
        let mut harness = Harness::new(&[CAT, CAT, CAT], no_change).await;
        let adopter = FakeAdopter::default();
        let refused = harness.splint_id(1);
        adopter.refuse(refused);
        let failure = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::WorkloadScope { splint_id, .. } if *splint_id == refused
        ));
        // The first scope was adopted and retained again, the third never
        // adopted, and nothing stopped.
        assert_eq!(adopter.count("adopt"), 1);
        assert_eq!(adopter.count("retain"), 1);
        assert_eq!(adopter.count("stop"), 0);
        let retained = harness.assert_recovered(failure.into_recovery());
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].splint_id(), harness.splint_id(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_mid_list_retains_every_scope_and_kills_nothing() {
        let mut harness = Harness::new(&[CAT, CAT, CAT], no_change).await;
        let adopter = FakeAdopter::default();
        let failing = harness.splint_id(1);
        crate::live::inject_adoption_reader_fault(failing);
        let failure = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::LiveRuntime { splint_id, .. } if *splint_id == failing
        ));
        // All three scopes were adopted; the staged first actor was aborted,
        // and every scope was retained again rather than stopped.
        assert_eq!(adopter.count("adopt"), 3);
        assert_eq!(adopter.count("retain"), 3);
        assert_eq!(adopter.count("stop") + adopter.count("release"), 0);
        assert_eq!(harness.assert_recovered(failure.into_recovery()).len(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_that_exits_after_capture_is_adopted_and_reaped() {
        let exiting = Mutex::new(None);
        let mut harness = Harness::new(&[CAT, "printf ready; read value; exit 3"], |splints, _| {
            for (_, splint) in splints {
                rustix::io::write(splint.session.master(), b"go\n").unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while exiting.lock().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the reading child exits");
                *exiting.lock().unwrap() = splints
                    .iter()
                    .find(|(_, splint)| !child_is_running(splint.evidence.pty_identity.child_pid()))
                    .map(|(_, splint)| splint.evidence.splint_id);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await;
        let exited = exiting.into_inner().unwrap().unwrap();
        let exited_dojo = harness
            .manifest
            .splints
            .iter()
            .find(|splint| splint.splint_id == exited)
            .unwrap()
            .dojo_id;
        // Systemd no longer confirms an exited child's scope.
        let adopter = FakeAdopter::default();
        adopter.refuse(exited);
        let committed = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap()
            .commit();
        assert_eq!(committed.exited_before_adoption, [exited]);
        assert_eq!(*adopter.0.reclaims.lock().unwrap(), [exited_dojo]);
        assert_eq!(committed.reclaimed_slices, [exited_dojo]);
        assert_eq!(adopter.count("adopt"), 1);
        for adopted in committed.splints {
            if adopted.splint_id == exited {
                // The committed actor reaps the child and publishes its exit.
                assert_eq!(adopted.runtime.wait().await.unwrap().code, Some(3));
            } else {
                assert_echoes(&adopted.runtime.handle(), "survivor").await;
                adopted.runtime.shutdown().await.unwrap();
            }
        }
        assert_eq!(adopter.count("stop"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mismatched_authority_fails_closed_before_any_scope_is_adopted() {
        // The prefix holds no forward pair.
        let mut harness = Harness::new(&[CAT], |_, manifest| {
            manifest.install_prefix = manifest.install_prefix.parent().unwrap().to_path_buf();
        })
        .await;
        let adopter = FakeAdopter::default();
        let failure = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::InstallPrefixMismatch
        ));
        harness.assert_recovered(failure.into_recovery());

        // A durable Topology one revision ahead of the manifest.
        let mut harness = Harness::new(&[CAT], no_change).await;
        let mut inputs = harness.inputs(Some(adopter.clone()));
        inputs
            .topology
            .create_lair("later", PathBuf::from("/tmp"))
            .unwrap();
        let failure = harness.adopt(inputs).await.unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::TopologyRevision { .. }
        ));
        harness.assert_recovered(failure.into_recovery());

        // A durable Topology at the same revision without the carried Splint.
        let mut harness = Harness::new(&[CAT], no_change).await;
        let mut inputs = harness.inputs(Some(adopter.clone()));
        inputs.topology = Topology::new();
        inputs
            .topology
            .create_lair("other", PathBuf::from("/tmp"))
            .unwrap();
        assert_eq!(inputs.topology.revision(), harness.topology.revision());
        let failure = harness.adopt(inputs).await.unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::MissingSplint(splint_id) if *splint_id == harness.splint_id(0)
        ));
        harness.assert_recovered(failure.into_recovery());

        // Required workload cgroups without a manager.
        let mut harness = Harness::new(&[CAT], no_change).await;
        let failure = harness.adopt(harness.inputs(None)).await.unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::WorkloadCgroupsUnavailable
        ));
        harness.assert_recovered(failure.into_recovery());
        assert_eq!(adopter.count("adopt"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_staged_adoption_returns_every_part() {
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let adopter = FakeAdopter::default();
        let staged = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap();
        let recovery = staged.abort();
        assert_eq!(adopter.count("retain"), 2);
        assert_eq!(adopter.count("stop") + adopter.count("release"), 0);
        assert_eq!(harness.assert_recovered(recovery).len(), 2);
    }

    /// A daemon that cannot build adoption's inputs refuses before adopting
    /// and still returns every part at its recorded number, killing nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_before_adoption_returns_every_part() {
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let failure = harness
            .stage
            .take()
            .unwrap()
            .refuse(AdoptionError::DaemonStartup("no metadata store".to_owned()));
        assert!(matches!(failure.error(), AdoptionError::DaemonStartup(_)));
        assert!(failure.to_string().contains("no metadata store"));
        assert!(harness.assert_recovered(failure.into_recovery()).is_empty());
    }

    /// The rollback executor's input for a refused harness candidate, with a
    /// guard deadline already passed so nothing can wait.
    fn rollback_exec() -> crate::handoff_rollback::RollbackExec {
        crate::handoff_rollback::RollbackExec {
            program: "splinterd".into(),
            workload_cgroups_required: false,
            environment: Vec::new(),
            guard_deadline: Instant::now(),
            pending: crate::handoff_rollback::PendingTermination::default(),
        }
    }

    /// Reaps the carried children after the executor dropped (and so closed)
    /// their PTY masters, which hangs them up.
    fn reap_hung_up(manifest: &HandoffManifestV1) {
        for splint in &manifest.splints {
            let pid = Pid::from_raw(i32::try_from(splint.pty.child_pid).unwrap()).unwrap();
            waitid(WaitId::Pid(pid), WaitIdOptions::EXITED).unwrap();
        }
    }

    /// The calling thread's blocked signal mask.
    fn signal_mask() -> nix::sys::signal::SigSet {
        let mut mask = nix::sys::signal::SigSet::empty();
        nix::sys::signal::pthread_sigmask(
            nix::sys::signal::SigmaskHow::SIG_BLOCK,
            None,
            Some(&mut mask),
        )
        .unwrap();
        mask
    }

    /// Plan 0061 M3.11: a refusal on a rollback generation's own adoption
    /// has no rollback edge. Its lifecycle ends failed, and the executor
    /// refuses it before touching a descriptor or the signal mask.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rollback_generation_has_no_rollback_edge() {
        let mut harness = Harness::new(&[CAT], |_, manifest| {
            manifest.kind = ManifestKind::Rollback;
        })
        .await;
        let failure = harness
            .stage
            .take()
            .unwrap()
            .refuse(AdoptionError::DaemonStartup("no metadata store".to_owned()));
        let recovery: crate::handoff_rollback::PreCommitRecovery = failure.into();
        assert!(!recovery.has_rollback_edge());
        let mask = signal_mask();
        let refused = crate::handoff_rollback::execute_rollback(recovery, &rollback_exec(), None);
        assert!(
            matches!(
                refused,
                crate::handoff_rollback::RollbackError::NoRollbackEdge
            ),
            "{refused}"
        );
        assert_eq!(signal_mask(), mask);
        reap_hung_up(&harness.manifest);
    }

    /// The recorded foreground group no longer matches the terminal's, as
    /// after a carried shell started or ended a foreground job in the exec
    /// window: a forward candidate refuses it at staging, and a rollback
    /// generation stages and adopts it (Plan 0061 M3.11a review). The
    /// terminal's session is still checked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_rollback_generation_tolerates_a_changed_foreground_group() {
        let moved = |manifest: &mut HandoffManifestV1| {
            for splint in &mut manifest.splints {
                splint.foreground_process_group = splint
                    .foreground_process_group
                    .map(|group| group.wrapping_add(100_000));
            }
        };
        let refused = Harness::try_new(&[CAT], Vec::new(), |_, manifest| moved(manifest)).await;
        let Err((error, manifest)) = refused else {
            panic!("a forward candidate staged a changed foreground group");
        };
        assert!(
            matches!(
                error,
                CandidateBootstrapError::Pty(splinterm_pty::PtyError::IdentityMismatch)
            ),
            "{error}"
        );
        reap_hung_up(&manifest);

        let mut harness = Harness::new(&[CAT], |_, manifest| {
            manifest.kind = ManifestKind::Rollback;
            moved(manifest);
        })
        .await;
        let committed = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap()
            .commit();
        assert!(committed.rollback);
        assert_echoes(&committed.splints[0].runtime.handle(), "after-rollback").await;
        shut_down(committed).await;
    }

    /// A carried program changed its terminal's kernel window size after
    /// capture (as `stty rows` would): a forward candidate refuses it at
    /// staging, and a rollback generation sets the recorded size back, so the
    /// kernel and the restored grid agree, and adopts (Plan 0061 M3.11a
    /// review).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_rollback_generation_restores_a_changed_window_size() {
        fn grow(splints: &[(u16, HandedOffSplint)], kept: &mut Vec<OwnedFd>) {
            for (_, splint) in splints {
                let master = splint.session.master();
                let mut size = rustix::termios::tcgetwinsize(master).unwrap();
                size.ws_row += 5;
                size.ws_col += 7;
                rustix::termios::tcsetwinsize(master, size).unwrap();
                kept.push(master.try_clone_to_owned().unwrap());
            }
        }

        let mut kept = Vec::new();
        let refused =
            Harness::try_new(&[CAT], Vec::new(), |splints, _| grow(splints, &mut kept)).await;
        let Err((error, manifest)) = refused else {
            panic!("a forward candidate staged a changed window size");
        };
        assert!(
            matches!(
                error,
                CandidateBootstrapError::Pty(splinterm_pty::PtyError::IdentityMismatch)
            ),
            "{error}"
        );
        drop(kept);
        reap_hung_up(&manifest);

        let mut kept = Vec::new();
        let mut harness = Harness::new(&[CAT], |splints, manifest| {
            manifest.kind = ManifestKind::Rollback;
            grow(splints, &mut kept);
        })
        .await;
        let recorded = harness.manifest.splints[0].size;
        let restored = rustix::termios::tcgetwinsize(&kept[0]).unwrap();
        assert_eq!(
            (
                restored.ws_row,
                restored.ws_col,
                restored.ws_xpixel,
                restored.ws_ypixel
            ),
            (
                recorded.rows,
                recorded.columns,
                recorded.pixel_width,
                recorded.pixel_height
            ),
            "rollback staging sets the recorded size back"
        );
        let committed = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap()
            .commit();
        assert!(committed.rollback);
        assert_echoes(&committed.splints[0].runtime.handle(), "after-resize").await;
        drop(kept);
        shut_down(committed).await;
    }

    /// The executor binds every recovered descriptor to the number the
    /// rollback manifest records and renumbers nothing: a recovery holding a
    /// descriptor elsewhere (the harness duplicates the manifest memfds)
    /// refuses before the signal mask, the guard, or exec.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rollback_refuses_a_descriptor_away_from_its_recorded_number() {
        let mut harness = Harness::new(&[CAT], no_change).await;
        let failure = harness
            .stage
            .take()
            .unwrap()
            .refuse(AdoptionError::DaemonStartup("no metadata store".to_owned()));
        let recovery: crate::handoff_rollback::PreCommitRecovery = failure.into();
        assert!(recovery.has_rollback_edge());
        assert_eq!(recovery.carried_splints(), Some(1));
        let mask = signal_mask();
        let refused = crate::handoff_rollback::execute_rollback(recovery, &rollback_exec(), None);
        assert!(
            matches!(
                refused,
                crate::handoff_rollback::RollbackError::Descriptors(
                    crate::handoff_exec::ExecBoundaryError::Renumbered { .. }
                )
            ),
            "{refused}"
        );
        assert_eq!(signal_mask(), mask);
        reap_hung_up(&harness.manifest);
    }

    /// The committed adoption names the installed daemon its image came from
    /// as the manifest recorded it, never the running memfd.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_committed_adoption_carries_the_recorded_daemon_image() {
        let mut harness = Harness::new(&[CAT], no_change).await;
        let recorded = harness.manifest.executable_pairs.forward.daemon.clone();
        let staged = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap();
        let committed = staged.commit();
        assert_eq!(
            committed.daemon_image,
            AdoptedDaemonImage {
                device: recorded.source_device,
                inode: recorded.source_inode,
                sha256: recorded.source_sha256,
            }
        );
        shut_down(committed).await;
    }

    /// A Dojo whose only Splint was excluded before capture holds no adopted
    /// scope, so its slice is reclaimed when systemd proves it empty, and
    /// a Dojo with an adopted scope is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_excluded_only_dojo_has_its_empty_slice_reclaimed() {
        let excluded_dojo = DojoId::new();
        let mut harness = Harness::new(&[CAT], |_, manifest| {
            manifest.excluded_splints.push(ManifestExcludedSplint {
                lair_id: LairId::new(),
                dojo_id: excluded_dojo,
                workload_dojo_id: None,
                splint_id: SplintId::new(),
                incarnation: 7,
                child_pid: 999_999,
                exit: None,
            });
        })
        .await;
        let adopter = FakeAdopter::default();
        let staged = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap();
        assert_eq!(*adopter.0.reclaims.lock().unwrap(), [excluded_dojo]);
        let committed = staged.commit();
        assert_eq!(committed.reclaimed_slices, [excluded_dojo]);
        shut_down(committed).await;
    }

    /// Each excluded Splint gets its real exit: its reaped child's status,
    /// else the one the old actor recorded, else the adoption default; a
    /// record of an older incarnation changes nothing.
    #[test]
    fn excluded_splints_are_finalized_with_their_real_exit() {
        let mut topology = Topology::new();
        let mut splint_ids = Vec::new();
        for name in ["reaped", "recorded", "unknown", "stale"] {
            let lair = topology.create_lair(name, PathBuf::from("/tmp")).unwrap();
            let LayoutNode::Leaf(splint) = &lair.dojos[0].root else {
                panic!("a new Lair has one Splint");
            };
            splint_ids.push(splint.id);
        }
        for splint_id in &splint_ids {
            topology.set_splint_last_incarnation(*splint_id, 5);
            topology.set_splint_state(*splint_id, SplintState::Exited(0));
        }
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap()
            .id();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !child_has_exited(child) {
            assert!(Instant::now() < deadline, "the child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        // PID 1 is never this process's child: its status cannot be reaped.
        let record = |index: usize, child_pid, incarnation, exit| ManifestExcludedSplint {
            lair_id: LairId::new(),
            dojo_id: DojoId::new(),
            workload_dojo_id: None,
            splint_id: splint_ids[index],
            incarnation,
            child_pid,
            exit,
        };
        let killed = Some(crate::handoff_manifest::ManifestProcessExit {
            code: None,
            signal: Some(9),
        });
        let records = [
            record(0, child, 5, None),
            record(1, 1, 5, killed),
            record(2, 1, 5, None),
            record(3, 1, 4, killed),
        ];
        let finalized = finalize_excluded(&mut topology, &records);
        let state = |index: usize| topology.find_splint(splint_ids[index]).unwrap().state;
        assert_eq!(state(0), SplintState::Exited(3));
        assert_eq!(state(1), SplintState::Exited(137));
        assert_eq!(state(2), SplintState::Exited(0));
        assert_eq!(state(3), SplintState::Exited(0));
        assert_eq!(finalized[0].1.and_then(|exit| exit.code), Some(3));
        assert_eq!(finalized[1].1.and_then(|exit| exit.signal), Some(9));
        assert!(finalized[2].1.is_none() && finalized[3].1.is_none());
        assert!(!child_has_exited(child), "the child was reaped");
    }

    /// A thread that exits between listing the tasks and reading its
    /// `children` file is skipped, not the whole pass; a task directory that
    /// cannot be read still fails.
    #[test]
    fn a_vanished_thread_does_not_abandon_the_child_list() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let tasks = std::env::temp_dir().join(format!(
            "sd-tasks-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for (task, children) in [
            ("100", Some("12 34 ")),
            ("101", None),
            ("102", Some("34 56")),
        ] {
            fs::create_dir_all(tasks.join(task)).unwrap();
            if let Some(children) = children {
                fs::write(tasks.join(task).join("children"), children).unwrap();
            }
        }
        assert_eq!(child_pids_in(&tasks).unwrap(), [12, 34, 56]);
        // The real list reads even while threads come and go.
        assert!(child_pids().is_ok());
        fs::remove_dir_all(&tasks).unwrap();
        assert!(child_pids_in(&tasks).is_err());
    }

    /// Exited children that are not carried are reaped; a carried child and
    /// a running one are left alone.
    #[test]
    fn only_exited_uncarried_children_are_reaped() {
        let spawn = |script: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .spawn()
                .unwrap()
                .id()
        };
        let exited = spawn("exit 4");
        let carried = spawn("exit 5");
        let mut running = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(child_has_exited(exited) && child_has_exited(carried)) {
            assert!(Instant::now() < deadline, "children did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let reaped = reap_exited_among([exited, carried, running.id()], &HashSet::from([carried]));
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].0, exited);
        assert_eq!(reaped[0].1.code, Some(4));
        assert!(
            child_has_exited(carried),
            "the carried child stays unreaped"
        );
        assert!(crate::handoff_exec::reap_exited_child(carried).is_some());
        running.kill().unwrap();
        running.wait().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_changed_install_pair_refuses_forward_but_not_rollback() {
        let mut harness = Harness::new(&[CAT], |_, manifest| {
            reinstall_daemon(&manifest.install_prefix);
        })
        .await;
        let failure = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::InstallPrefixMismatch
        ));
        harness.assert_recovered(failure.into_recovery());

        // Rollback keeps the Splints and reports the changed pair.
        let mut harness = Harness::new(&[CAT], |_, manifest| {
            manifest.kind = ManifestKind::Rollback;
            reinstall_daemon(&manifest.install_prefix);
        })
        .await;
        let committed = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap()
            .commit();
        assert!(committed.rollback);
        assert!(committed.install_pair_mismatch);
        assert_echoes(&committed.splints[0].runtime.handle(), "after-rollback").await;
        shut_down(committed).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_old_uncontained_child_is_adopted_uncontained_only_when_cgroups_are_optional() {
        // Optional cgroups, and systemd has neither the scope nor the slice:
        // the child runs uncontained, its sibling keeps its scope.
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let unplaced = harness.splint_id(0);
        let adopter = FakeAdopter::default();
        adopter.refuse(unplaced);
        adopter.0.unplaced.lock().unwrap().insert(unplaced);
        let mut inputs = harness.inputs(Some(adopter.clone()));
        inputs.workload_cgroups_required = false;
        let committed = harness.adopt(inputs).await.unwrap().commit();
        assert_eq!(adopter.count("adopt"), 1);
        assert!(committed.exited_before_adoption.is_empty());
        for adopted in &committed.splints {
            assert_echoes(&adopted.runtime.handle(), "uncontained").await;
        }
        shut_down(committed).await;
        assert_eq!(adopter.count("release"), 1);
        assert_eq!(adopter.count("stop"), 0);

        // Required cgroups keep the sibling-kill rule for the same child.
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let unplaced = harness.splint_id(0);
        let adopter = FakeAdopter::default();
        adopter.refuse(unplaced);
        adopter.0.unplaced.lock().unwrap().insert(unplaced);
        let failure = harness
            .adopt(harness.inputs(Some(adopter.clone())))
            .await
            .unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::WorkloadScope { splint_id, .. } if *splint_id == unplaced
        ));
        harness.assert_recovered(failure.into_recovery());

        // So does a loaded slice with optional cgroups: it could stop under
        // an uncounted child.
        let mut harness = Harness::new(&[CAT, CAT], no_change).await;
        let refused = harness.splint_id(0);
        let adopter = FakeAdopter::default();
        adopter.refuse(refused);
        let mut inputs = harness.inputs(Some(adopter.clone()));
        inputs.workload_cgroups_required = false;
        let failure = harness.adopt(inputs).await.unwrap_err();
        assert!(matches!(
            failure.error(),
            AdoptionError::WorkloadScope { splint_id, .. } if *splint_id == refused
        ));
        harness.assert_recovered(failure.into_recovery());
        assert_eq!(adopter.count("stop"), 0);
    }

    #[test]
    fn only_carried_splints_are_running_after_adoption() {
        let mut topology = Topology::new();
        let carried = topology
            .create_lair("carried", PathBuf::from("/tmp"))
            .unwrap()
            .dojos[0]
            .default_focus;
        let stale = topology
            .create_lair("stale", PathBuf::from("/tmp"))
            .unwrap()
            .dojos[0]
            .default_focus;
        assert!(topology.set_splint_state(stale, SplintState::Running));
        mark_adopted_states(&mut topology, &HashSet::from([carried]));
        assert_eq!(
            topology.find_splint(carried).unwrap().state,
            SplintState::Running
        );
        assert_eq!(
            topology.find_splint(stale).unwrap().state,
            SplintState::Exited(0)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_forward_adoption_retains_rollback_executables_for_chained_reexec() {
        let mut harness = Harness::new(&[CAT], no_change).await;
        let expected_daemon_sha256 = harness
            .manifest
            .executable_pairs
            .forward
            .daemon
            .source_sha256;
        let expected_client_sha256 = harness
            .manifest
            .executable_pairs
            .forward
            .client
            .source_sha256;

        let staged = harness
            .adopt(harness.inputs(Some(FakeAdopter::default())))
            .await
            .unwrap();
        assert_eq!(staged.daemon_generation(), 2);
        let committed = staged.commit();
        assert_eq!(committed.source_daemon_generation, 1);
        assert_eq!(committed.daemon_generation, 2);

        // Adopted generation retains its sealed daemon+client rollback pair across commit
        // so a second consecutive live upgrade (generation 2 -> 3) needs no restart.
        let retained = committed
            .retained_rollback
            .expect("committed forward adoption must retain rollback executables");
        assert_eq!(
            retained.pair().daemon().snapshot().sha256,
            expected_daemon_sha256
        );
        assert_eq!(
            retained.pair().client().snapshot().sha256,
            expected_client_sha256
        );
        assert!(committed.install_prefix.names_pair(retained.pair()));

        // Verify the next generation advances cleanly to 3.
        assert_eq!(committed.daemon_generation.checked_add(1), Some(3));

        for adopted in committed.splints {
            adopted.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_and_exited_floats_survive_durable_forward_and_rollback_adoption() {
        for kind in [ManifestKind::Forward, ManifestKind::Rollback] {
            let mut harness =
                Harness::stage_fleet(TestFleet::Floating, kind, Vec::new(), no_change)
                    .await
                    .unwrap();
            let dojo = harness.manifest.splints[0].dojo_id;
            let floats = harness.topology.floating_splints(dojo);
            assert_eq!(floats.len(), 2);
            assert!(
                floats
                    .iter()
                    .all(|pane| matches!(pane.splint.state, SplintState::Exited(_)))
            );
            let committed = harness
                .adopt(harness.inputs(Some(FakeAdopter::default())))
                .await
                .unwrap()
                .commit();
            assert_eq!(committed.rollback, kind == ManifestKind::Rollback);
            let floats = committed.topology.floating_splints(dojo);
            assert_eq!(floats.len(), 2);
            let mut live = 0;
            for entry in floats {
                let pane = &entry.splint;
                let carried = committed.splints.iter().find(|s| s.splint_id == pane.id);
                if let Some(carried) = carried {
                    live += 1;
                    assert_eq!(pane.state, SplintState::Running);
                    assert_eq!(pane.last_incarnation, Some(carried.incarnation.value()));
                    assert_echoes(&carried.runtime.handle(), "float-survived").await;
                } else {
                    assert!(matches!(pane.state, SplintState::Exited(_)));
                    assert!(
                        ProcessIncarnation::allocate().value() > pane.last_incarnation.unwrap()
                    );
                }
            }
            assert_eq!(live, 1);
            shut_down(committed).await;
        }
    }

    #[test]
    fn verify_topology_accepts_carried_floating_splints() {
        let mut topology = Topology::new();
        let (lair_id, dojo_id) = {
            let lair = topology
                .create_lair("float", PathBuf::from("/tmp"))
                .unwrap();
            (lair.id, lair.dojos[0].id)
        };
        let rev = topology.revision();
        let floating_splint = splinterm_core::Splint::shell(PathBuf::from("/tmp"));
        let floating_id = floating_splint.id;
        let rect = splinterm_core::FloatingRect::new(100, 100, 500, 500).unwrap();
        topology
            .add_floating_splint_at(rev, dojo_id, floating_splint, true, rect)
            .unwrap();
        assert!(topology.set_splint_last_incarnation(floating_id, 42));
        assert!(topology.set_splint_state(floating_id, SplintState::Running));
        let excluded = splinterm_core::Splint::shell(PathBuf::from("/tmp"));
        let excluded_id = excluded.id;
        topology
            .add_floating_splint_at(topology.revision(), dojo_id, excluded, false, rect)
            .unwrap();
        assert!(topology.set_splint_last_incarnation(excluded_id, 43));
        assert!(topology.set_splint_state(excluded_id, SplintState::Running));
        let mut topology = TopologyDocument::from_topology(&topology)
            .unwrap()
            .into_topology()
            .unwrap();
        assert!(matches!(
            topology.find_splint(floating_id).unwrap().state,
            SplintState::Exited(_)
        ));

        let mut manifest = crate::handoff_manifest::tests::minimal_manifest_for_splint(
            lair_id,
            dojo_id,
            floating_id,
        );
        manifest.topology_revision = topology.revision().get();
        manifest.durable_state_generation = topology.revision().get();
        verify_topology(&manifest, &topology).unwrap();
        mark_adopted_states(&mut topology, &HashSet::from([floating_id]));
        reserve_recorded_incarnations(&topology);
        assert_eq!(
            topology.find_splint(floating_id).unwrap().state,
            SplintState::Running
        );
        assert!(matches!(
            topology.find_splint(excluded_id).unwrap().state,
            SplintState::Exited(_)
        ));
        assert_eq!(
            topology.close_floating_splint_at(topology.revision(), floating_id),
            Err(splinterm_core::TopologyError::SplintStillLive(floating_id))
        );
        topology
            .close_floating_splint_at(topology.revision(), excluded_id)
            .unwrap();
    }
}
